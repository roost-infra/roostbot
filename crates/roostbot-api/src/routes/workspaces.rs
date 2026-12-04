//! 工作区：CRUD + `home` + `quota`，以及文件接口共用的"取工作区 / 造文件系统"。
//!
//! 三条边界：
//! 1. **归属**：`workspace.owner_id` 必须等于 token 派生的 `user_id`；
//!    不匹配一律 404（不区分"不存在"与"无权查看"，避免探测）。
//! 2. **根目录**：`root_path` 由服务端算出来（新行
//!    `<data_dir>/workspaces/<owner>/<dir_name>`，旧行 `<data_dir>/workspaces/<id>`），
//!    请求体里没有这个字段，客户端无从影响。`dir_name` 是名字的规范化拼写
//!    （规则见 [`crate::workspace_names`]）；旧工作区等于 id，路径不变。
//! 3. **权限**：`access` → `SandboxPolicy` 的映射只在 [`access_policy`] 一处做，
//!    文件接口不各自判断（否则迟早有一处漏判）。`.agents/*` 挂载点的写权限
//!    跟同一个 `access` 走，见 [`workspace_composite_fs`]。
//! 4. **工作区权威**（issue #174）：远端 provider（daytona）下工作区内容在沙箱里，
//!    HTTP 文件面与回合内文件工具共用 [`workspace_default_backend`] 选出的
//!    `SandboxFs`；local / docker 仍以宿主目录为默认后端。`.agents/*` 永远走宿主。
//!
//! 仍**直接操作宿主目录**的路径（流式下载、签名下载、分片上传、路径解析）
//! 继续用 [`workspace_backend`]：`ExecServer` 目前只有文本 read/write，没有二进制
//! 流式接口，这些端点迁移到沙箱是后续工作（见 `docs/design/sandbox-providers.md`
//! §15 的已知限制）。备份 / 恢复同样只认宿主，远端 provider 下返回 501
//! `workspace_backup_unsupported`，不返回漏文件的"成功"。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use roostbot_core::{ComputerId, WorkspaceId};
use roostbot_policy::SandboxPolicy;
use roostbot_protocol::workspace::{Workspace, WorkspaceAccess, WorkspaceQuota, WorkspaceStatus};
use roostbot_store::ResourceTier;
use roostbot_tools::{
    CompositeFs, FileSystem, FsLimits, LocalFs, Mount, SKILLS_PREFIX, SandboxFs,
    USER_MEMORY_PREFIX, WORKSPACE_MEMORY_PREFIX,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::computers::{ComputerService, CreateComputer, always_on_quota};
use crate::error::ApiError;
use crate::skills_fs::SkillFs;
use crate::state::AppState;
use crate::tier::plan_tier;
use crate::workspace_names::{
    HOME_DIR_NAME, WorkspaceNameError, checked_workspace_name, dir_name_key, workspace_folder_name,
};
use axum::http::Method;
use axum::routing::{delete, get, post, put};

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/workspaces", || get(list_workspaces)),
    route(Method::POST, "/api/v1/workspaces", || {
        post(create_workspace)
    }),
    // 静态段必须写在 `{workspace_id}` 之前（matchit 静态优先，但顺序更易读）。
    route(Method::GET, "/api/v1/workspaces/home", || {
        get(home_workspace)
    }),
    // 前端（dsalpha web）用 POST 建/取 home；GET 是同一语义的别名。
    route(Method::POST, "/api/v1/workspaces/home", || {
        post(home_workspace)
    }),
    // 静态段必须写在 `{workspace_id}` 之前：`/quota` 不是工作区 id。
    route(Method::GET, "/api/v1/workspaces/quota", || {
        get(workspace_quota)
    }),
    route(Method::GET, "/api/v1/workspaces/{workspace_id}", || {
        get(get_workspace)
    }),
    route(Method::PUT, "/api/v1/workspaces/{workspace_id}", || {
        put(update_workspace)
    }),
    route(Method::DELETE, "/api/v1/workspaces/{workspace_id}", || {
        delete(delete_workspace)
    }),
    // 重排是批量接口，路径里没有 id；静态段先于 `{workspace_id}` 注册。
    route(Method::POST, "/api/v1/workspaces/reorder", || {
        post(reorder_workspaces)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 列表默认条数 / 上限（与 `docs/contracts/api-v1.md` §1 的分页约定一致）。
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
/// 单次可跳过的行数上限。只是防呆：存储层的 `list` 只有 `limit`，
/// 内存里切片前先按 `limit + offset` 取，不限制的话一次请求能把整表拉出来。
const MAX_OFFSET: usize = 10_000;

/// Home 工作区的名字。存储层用部分唯一索引 `(user_id) where name = 'home'`
/// 认它，所以 `is_home` 也按这个名字算——两处判定必须是同一个。
const HOME_WORKSPACE_NAME: &str = HOME_DIR_NAME;
/// 描述的长度上限：只是防呆，不是业务规则（名字的上限在
/// [`crate::workspace_names`]）。
const MAX_DESCRIPTION_CHARS: usize = 2_000;
/// 单次重排的 id 数上限（只是防呆）。
const MAX_REORDER_IDS: usize = 500;

/// 工作区响应体。
///
/// 是 `api-v1.md` §2.4 的超集：多 `description`（批次 1 新增字段）与 `quota`
/// （v1 固定值，接计费前不统计）。**加字段是兼容变更**；改已有字段是破坏性变更。
#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceView {
    pub id: WorkspaceId,
    /// dsalpha 的 `Workspace.workspace_id`：`id` 的别名（P0.0 形状契约）。
    /// `id` 保留给旧消费方，P2.1 再决定是否收敛成只有一个。
    pub workspace_id: WorkspaceId,
    pub owner_id: String,
    pub name: String,
    pub description: Option<String>,
    pub access: WorkspaceAccess,
    pub status: WorkspaceStatus,
    pub root_path: String,
    pub quota: WorkspaceQuota,
    /// 用户 Home。存储层对 Home 的判定就是"名为 home 的那间"
    /// （`WorkspaceRepo::ensure_home` 的 `where name = 'home'`），这里如实映射。
    pub is_home: bool,
    /// dsalpha `Workspace.config`：客户端可见的配置。
    ///
    /// v1 的 `workspaces` 表没有 config 列，也没有写它的接口——这里如实给
    /// **空对象**（= "没有配置"），不编内容。真存了 config 再填这里。
    ///
    /// 工作区**工具面**配置不是这个字段：它在独立的
    /// `workspace_tool_settings` 表，走 `GET/PUT /workspaces/{id}/tool-surface`
    /// （ADR 0032）。两者语义不同，不要在这里合并。
    pub config: Value,
    /// 沙箱档位。v1 的档位在**电脑**上（`computers.resource_tier`），工作区行
    /// 没有这一列 → 恒 `null`（前端类型本来就是 `resource_tier?`）。
    pub resource_tier: Option<ResourceTier>,
    /// 工作区在磁盘上的目录名：`root_path` 的最后一段。
    /// 前端拿它拼电脑内的相对路径（`<computer.root_dir>/<dir_name>`）。
    pub dir_name: String,
    /// 工作区跑在哪台电脑上。v1 没有"工作区 → 电脑"的绑定列 → 恒 `null`
    /// （Home 也从不绑电脑，与前端注释 "Absent on Home" 一致）。
    pub computer_id: Option<String>,
    /// 改名搬过的历史目录名，最近的在前。v1 不支持改名搬目录 → 恒空数组
    /// （`[]` = "没搬过"，不是"不知道"）。
    pub previous_dir_names: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// 工作区的目录名。旧行（`dir_name` 为空）按 id 处理，保持字段非空且与
/// [`AppState::workspace_root`] 的回退一致。
fn dir_name_of(workspace: &Workspace) -> String {
    if workspace.dir_name.is_empty() {
        workspace.id.to_string()
    } else {
        workspace.dir_name.clone()
    }
}

impl WorkspaceView {
    #[must_use]
    fn of(workspace: &Workspace) -> Self {
        Self {
            id: workspace.id,
            workspace_id: workspace.id,
            owner_id: workspace.owner_id.clone(),
            name: workspace.name.clone(),
            description: workspace.description.clone(),
            access: workspace.access,
            status: workspace.status,
            root_path: workspace.root_path.clone(),
            quota: WorkspaceQuota::default(),
            is_home: workspace.name == HOME_WORKSPACE_NAME,
            // P2.1：前端 `Workspace` 的字段（内部没有对应列的给诚实默认值）。
            config: json!({}),
            resource_tier: None,
            dir_name: dir_name_of(workspace),
            computer_id: workspace.computer_id.map(|id| id.to_string()),
            previous_dir_names: Vec::new(),
            created_at: workspace.created_at.clone(),
            updated_at: workspace.updated_at.clone(),
        }
    }
}

/// 响应视图：`root_path` 一律按**当前** `data_dir` 渲染。
///
/// 数据目录搬过家时库里的旧值会过期；文件接口本来也只认当前 `data_dir`
/// （[`workspace_fs`]），所以响应里不应该出现另一个路径。
pub(crate) fn view(state: &AppState, workspace: &Workspace) -> WorkspaceView {
    let mut view = WorkspaceView::of(workspace);
    view.root_path = state
        .workspace_root(workspace)
        .to_string_lossy()
        .into_owned();
    // `dir_name` 与 `root_path` 的最后一段必须一致（两者都来自 workspace.dir_name）。
    view.dir_name = dir_name_of(workspace);
    view
}

// ---------------------------------------------------------------- 请求体

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<usize>,
    /// 偏移。前端 `useWorkspaces` 一直带这个参数；存储层 `list` 只有 `limit`，
    /// 所以这里按 `limit + offset` 取再切片（见 [`list_workspaces`]）。
    #[serde(default)]
    pub offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct CreateBody {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// 不传就是 `workspace_write`（默认能写自己的目录）。
    #[serde(default)]
    pub access: Option<WorkspaceAccess>,
    /// 把工作区放到自己的哪台电脑上。不传 = 主电脑（没有电脑时自动建一台）；
    /// 不是自己的电脑一律 404（不泄露存在性）。
    #[serde(default)]
    pub computer_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateBody {
    pub name: String,
    /// PUT 是**整份替换**：不传等于清空描述。
    #[serde(default)]
    pub description: Option<String>,
    /// 不传保留原值（前端只改名字时不该顺手把权限降级）。
    #[serde(default)]
    pub access: Option<WorkspaceAccess>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ReorderBody {
    /// 期望的展示顺序（按数组下标写 `position`；没列出的保持原值）。
    #[serde(default)]
    pub ids: Vec<String>,
}

// ---------------------------------------------------------------- 共用助手

pub(crate) fn parse_workspace_id(raw: &str) -> Result<WorkspaceId, ApiError> {
    raw.parse::<WorkspaceId>()
        .map_err(|_| ApiError::BadRequest("workspace_id 不是合法 UUID".to_owned()))
}

/// 取当前用户的工作区。不存在与不属于自己都返回 404（不泄露存在性）。
pub(crate) async fn workspace_for(
    state: &AppState,
    principal: &Principal,
    raw_id: &str,
) -> Result<Workspace, ApiError> {
    let workspace_id = parse_workspace_id(raw_id)?;
    let Some(workspace) = state.stores.workspace.get(workspace_id).await? else {
        return Err(ApiError::NotFound("工作区不存在".to_owned()));
    };
    if workspace.owner_id != principal.user_id {
        return Err(ApiError::NotFound("工作区不存在".to_owned()));
    }
    Ok(workspace)
}

/// 按 id 取工作区，**不做归属校验**。只给"令牌即授权"的端点用
/// （`files/by-token`：签名里已经绑定了 workspace，Bearer 不存在）。
/// 有 Bearer 的接口一律走 [`workspace_for`]。
pub(crate) async fn workspace_by_id(state: &AppState, raw_id: &str) -> Result<Workspace, ApiError> {
    let workspace_id = parse_workspace_id(raw_id)?;
    state
        .stores
        .workspace
        .get(workspace_id)
        .await?
        .ok_or_else(|| ApiError::NotFound("工作区不存在".to_owned()))
}

/// 幂等建目录（`root_path` 可能因为数据目录被清空而不存在）。
pub(crate) fn ensure_dir(path: &Path) -> Result<(), ApiError> {
    std::fs::create_dir_all(path).map_err(|_| ApiError::Internal("工作区根目录不可用".to_owned()))
}

/// `access` → `SandboxPolicy` 的唯一映射。
///
/// `writable_root` 是**后端看到的绝对根**：local / docker 是宿主工作区目录，
/// 远端 provider 是沙箱里的映射路径（`/home/workspace/<dir>`）。两套根共用
/// 这一份权限语义，避免"宿主能写、沙箱不能写"的漂移。
fn access_policy(access: WorkspaceAccess, writable_root: String) -> SandboxPolicy {
    // 本地开发逃生门：显式 `ROOSTBOT_UNSAFE_FULL_ACCESS=1` 时忽略 access。
    // 生产不得设置；名字里的 UNSAFE 是字面意思。
    if roostbot_core::flags::unsafe_full_access_from_env() {
        return SandboxPolicy::DangerFullAccess;
    }
    match access {
        WorkspaceAccess::ReadOnly => SandboxPolicy::ReadOnly {
            network_access: false,
        },
        // writable_roots 用 canonicalize 后的绝对路径：macOS 上 /var 会被解析成
        // /private/var，目标路径经 resolve() 后也是 canonical 形状。
        WorkspaceAccess::WorkspaceWrite => SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![writable_root],
            network_access: false,
            excluded: Vec::new(),
        },
        WorkspaceAccess::Full => SandboxPolicy::DangerFullAccess,
    }
}

/// 按 `access` 造**宿主默认后端**（LocalFs）；权限映射只有 [`access_policy`] 一处。
///
/// 远端 provider 下文件面板/文件工具不用它当默认后端（见
/// [`workspace_default_backend`]），但下载、分片上传、备份这类**仍直接操作
/// 宿主目录**的路径继续用它（见模块文档的边界）。
pub(crate) fn workspace_backend(
    state: &AppState,
    workspace: &Workspace,
) -> Result<LocalFs, ApiError> {
    // 以服务端算出的路径为准，不信库里的旧值被外部改过的情况：
    // root_path 前缀必须就是 `<data_dir>/workspaces/`。
    let root = canonical_root(state, workspace)?;
    ensure_dir(&root)?;
    let policy = access_policy(workspace.access, root.to_string_lossy().into_owned());
    Ok(LocalFs::new(root, policy))
}

/// 工作区**默认后端**：远端 provider 是沙箱（工作区唯一权威），否则宿主目录。
///
/// 这是 HTTP 文件面与回合内文件工具**共用的唯一入口**（issue #174）：
/// - 远端 provider（daytona）→ [`roostbot_tools::SandboxFs`]，相对路径先做与
///   `cwd` 同一套映射，再经 [`roostbot_ports::ExecServer`] 读写。`create` 时的
///   上行同步只是冷启动种子，之后沙箱才是真相；
/// - local / docker / 注入执行器 → `host`（宿主目录；docker 是 bind mount，
///   两者本来就是同一份文件）。
///
/// `.agents/*` 不在这里：它们由 [`workspace_composite_fs`] 的挂载点路由到宿主，
/// 记忆/技能永远不进沙箱（见模块文档）。
fn workspace_default_backend(
    state: &AppState,
    workspace: &Workspace,
    host: LocalFs,
) -> Arc<dyn FileSystem> {
    let Some(kind) = crate::sandbox::remote_workspace_authority(state) else {
        return Arc::new(host);
    };
    let host_root = host.root().to_path_buf();
    let sandbox_root = crate::sandbox::default_cwd(kind, &host_root);
    let server = crate::sandbox::lazy_exec_server(
        state,
        workspace.id,
        workspace.owner_id.clone(),
        workspace.dir_name.clone(),
    );
    let policy = access_policy(workspace.access, sandbox_root.clone());
    Arc::new(SandboxFs::new(server, host_root, sandbox_root, policy))
}

/// 子代理面的默认后端：工作区根**再往下**一个子目录（issue #190 第 5 条）。
///
/// 宿主目录 / 远端沙箱两个分支与 [`workspace_default_backend`] 一一对应，唯一的
/// 区别是根路径多一层 `sub_dir`；远端那条用 `default_cwd(工作区根)` + `sub_dir`
/// 拼，与 `crate::sandbox::turn_exec` 的 cwd 是同一个算法（两处漂移会让容器里的
/// 文件工具与 `run_command` 看到不同的目录）。
fn scoped_default_backend(
    state: &AppState,
    workspace: &Workspace,
    host: LocalFs,
    sub_dir: &str,
) -> Arc<dyn FileSystem> {
    let workspace_root = host.root().to_path_buf();
    let root = workspace_root.join(sub_dir);
    let _ = ensure_dir(&root);
    let Some(kind) = crate::sandbox::remote_workspace_authority(state) else {
        // 宿主面：策略的根就是文件真正落在哪儿。
        let policy = access_policy(workspace.access, root.to_string_lossy().into_owned());
        return Arc::new(LocalFs::new(root, policy));
    };
    // 远端面：`WorkspaceWrite` 判的是**沙箱路径**（容器里能写哪儿），不是宿主路径。
    // 与 `workspace_default_backend` 同一条规则，否则远端工作区的写权限会在
    // 子代理这一层悄悄变成"什么都没权限"或"哪儿都能写"。
    let sandbox_root = format!(
        "{}/{}",
        crate::sandbox::default_cwd(kind, &workspace_root).trim_end_matches('/'),
        sub_dir.trim_start_matches('/')
    );
    let policy = access_policy(workspace.access, sandbox_root.clone());
    let server = crate::sandbox::lazy_exec_server(
        state,
        workspace.id,
        workspace.owner_id.clone(),
        workspace.dir_name.clone(),
    );
    Arc::new(SandboxFs::new(server, root, sandbox_root, policy))
}

/// 工作区文件系统 = 默认后端（工作区目录）+ `.agents/*` 挂载点。
///
/// **每请求 / 每回合按身份现场构造，禁止缓存进 `AppState`。** 这个组合绑定了
/// `user_id`（用户记忆的根、技能的作用域），跨请求复用会把一个用户的记忆
/// 读写给另一个用户——dsalpha 的源码注释专门警告过这一点
/// （`docs/design/memory.md` §2）。
///
/// ## 两个身份参数（批次 6d）
///
/// `scopes` = 这一面允许看见的记忆层（`bots.memory_scopes`）：
/// - `"user"` / `"workspace"` 在列表里 → 该层挂载；不在 → **挂载但标成隐藏**
///   （读按 404、写按 403 `memory_scope_denied`，见 `CompositeFs` 的模块文档）；
/// - **空数组 = 不限制**（v1 兼容语义：存量 bot 与测试夹具没有 scopes 字段，
///   而 HTTP 用户面也传空，见 [`workspace_composite_fs_full`]）。显式收紧必须给出
///   非空集合；把空集合解释成"什么都看不见"会让所有存量 bot 立刻失去记忆。
///
/// `skills` = 技能白名单（`bots.skills`）；`None` 或空 = 全部已启用技能。
///
/// **边界：这条裁剪只属于 agent 面。** 用户的 HTTP 面（`/workspaces/*/files`、
/// `/memory/*`）永远按 principal 全量构造——记忆是用户自己的，bot 的 scope
/// 不该限制用户查看或管理它。见 [`workspace_composite_fs_full`] 与
/// `routes::memory` 的实现。
///
/// **默认后端按 provider 选**（[`workspace_default_backend`]）：远端 provider
/// （daytona）下工作区内容在沙箱里，HTTP 文件面与回合内文件工具用**同一个**
/// `SandboxFs` 后端，不再各看一眼（issue #174）；local / docker 仍是宿主目录。
pub(crate) fn workspace_composite_fs(
    state: &AppState,
    principal: &Principal,
    workspace: &Workspace,
    scopes: &[String],
    skills: Option<&[String]>,
) -> Result<Arc<dyn FileSystem>, ApiError> {
    workspace_composite_fs_in(state, principal, workspace, scopes, skills, None)
}

/// 同 [`workspace_composite_fs`]，但把**默认后端**下移到一个子目录（issue #190 第 5 条）。
///
/// `sub_dir` = 子代理的独立工作目录（相对工作区根，如 `.subagents/sa-1a2b3c4d`）。
/// 只有默认后端跟着下移；`.agents/*` 三个挂载点**仍然挂在工作区级**——记忆与技能
/// 是用户 / 工作区的资产，不是这一次任务的产物，跟着子代理走会让它看到一份空的
/// 记忆（那是最糟的"能跑但什么都没记住"）。
///
/// 远端 provider 的映射刻意与 [`crate::sandbox::default_cwd`] 同源：
/// `<工作区在容器里的路径>/<子目录>`，而不是让 `default_cwd` 去猜子目录的名字
/// （它只看 basename，嵌套目录会算错）。
pub(crate) fn workspace_composite_fs_in(
    state: &AppState,
    principal: &Principal,
    workspace: &Workspace,
    scopes: &[String],
    skills: Option<&[String]>,
    sub_dir: Option<&str>,
) -> Result<Arc<dyn FileSystem>, ApiError> {
    let backend = workspace_backend(state, workspace)?;
    // `.agents/**` 的写权限跟工作区 `access` 一致：只读工作区里连记忆也不能写。
    let writable = roostbot_core::flags::unsafe_full_access_from_env()
        || !matches!(workspace.access, WorkspaceAccess::ReadOnly);

    // 用户记忆（跨工作区）：根由服务端按 principal 决定，不接受客户端传。
    let user_root = state.stores.memory.user_root(&principal.user_id);
    ensure_dir(&user_root)?;
    // 工作区记忆：跟着工作区根目录走。
    let workspace_memory_root = state.stores.memory.workspace_root(backend.root());
    ensure_dir(&workspace_memory_root)?;

    let limits = state.stores.memory.limits();
    let fs_limits = FsLimits {
        max_entry_bytes: limits.max_entry_bytes,
        max_total_bytes: limits.max_total_bytes,
    };
    // 空 = 不限制（v1 兼容），非空 = 白名单。
    let allows = |scope: &str| scopes.is_empty() || scopes.iter().any(|item| item == scope);
    // 挂载点后端的写权限不靠各自的 `SandboxPolicy`：它们的根在工作区之外，
    // 由 `CompositeFs::writable`（来自 `access`）统一判，避免两套判定漂移。
    let mut user_mount = Mount::new(
        USER_MEMORY_PREFIX,
        Arc::new(LocalFs::new(user_root, SandboxPolicy::DangerFullAccess)),
    )
    .with_limits(fs_limits);
    if !allows("user") {
        user_mount = user_mount.deny_scope("user");
    }
    let mut workspace_mount = Mount::new(
        WORKSPACE_MEMORY_PREFIX,
        Arc::new(LocalFs::new(
            workspace_memory_root,
            SandboxPolicy::DangerFullAccess,
        )),
    )
    .with_limits(fs_limits);
    if !allows("workspace") {
        workspace_mount = workspace_mount.deny_scope("workspace");
    }

    let mut skill_fs = SkillFs::new(
        Arc::clone(&state.stores.skills),
        principal.user_id.clone(),
        Some(workspace.id),
    );
    if let Some(skills) = skills {
        // 空列表交给 `with_allowed` 归一到 None（= 全部），与 `bots.skills` 的语义一致。
        skill_fs = skill_fs.with_allowed(skills.to_vec());
    }
    // T7a：磁盘上 agent 自装的技能（`.agents/skills/<name>/`）也投影进同一棵树。
    // 没有 DB 行、`sourceType: agent`，读得到、写不走这里（挂载点仍只读）。
    let skill_fs = skill_fs.with_agent_root(state.workspace_root(workspace));

    let mounts = vec![
        user_mount,
        workspace_mount,
        Mount::new(SKILLS_PREFIX, Arc::new(skill_fs)),
    ];
    let default = match sub_dir.map(str::trim).filter(|dir| !dir.is_empty()) {
        Some(sub_dir) => scoped_default_backend(state, workspace, backend, sub_dir),
        None => workspace_default_backend(state, workspace, backend),
    };
    Ok(Arc::new(CompositeFs::new(default, mounts, writable)))
}

/// **用户面**的工作区文件系统：记忆层与技能都按全量挂载（不做身份裁剪）。
///
/// 所有 HTTP 文件接口走这里。与 [`workspace_composite_fs`] 的区别只有"谁看得见
/// 哪些层"：用户的 scope 是授权边界（principal），bot 的 scope 是 agent 的
/// 行为边界，两者不能混用——否则一个 bot 的 `memory_scopes` 会顺手把用户
/// 自己管理记忆的接口也关掉。
pub(crate) fn workspace_composite_fs_full(
    state: &AppState,
    principal: &Principal,
    workspace: &Workspace,
) -> Result<Arc<dyn FileSystem>, ApiError> {
    workspace_composite_fs(state, principal, workspace, &[], None)
}

/// 取（必要时建）当前用户的 home 工作区。
///
/// `knowledge` 这类**没有 workspace_id 的接口**都挂在 home 工作区上，语义与
/// `GET /workspaces/home` 完全一致（幂等，并发由存储层部分唯一索引保证）。
pub(crate) async fn ensure_home_workspace(
    state: &AppState,
    principal: &Principal,
) -> Result<Workspace, ApiError> {
    let candidate = new_workspace(
        state,
        &principal.user_id,
        HOME_WORKSPACE_NAME,
        None,
        WorkspaceAccess::WorkspaceWrite,
        HOME_DIR_NAME.to_owned(),
        // Home 不绑电脑：它是控制面的"跨工作区"入口，执行面在回合里按线程解析。
        None,
    );
    let stored = state.stores.workspace.ensure_home(candidate).await?;
    ensure_dir(&state.workspace_root(&stored))?;
    Ok(stored)
}

pub(crate) fn canonical_root(state: &AppState, workspace: &Workspace) -> Result<PathBuf, ApiError> {
    let root = PathBuf::from(&workspace.root_path);
    let expected = state.workspace_root(workspace);
    if root != expected {
        // 库里的 root_path 与当前 data_dir 不一致（数据目录搬过家）：
        // 按当前配置重建，不沿用旧路径——否则可能指向别的部署目录。
        tracing::warn!(
            workspace = %workspace.id,
            old = %root.display(),
            new = %expected.display(),
            "工作区 root_path 与 data_dir 不一致，改用当前 data_dir"
        );
    }
    ensure_dir(&expected)?;
    // canonicalize 失败（极少：并发删目录）就退回未解析路径，交给 LocalFs 报错。
    Ok(std::fs::canonicalize(&expected).unwrap_or(expected))
}

/// 名字规则错误 → 400 `workspace_name_invalid`。
///
/// 形状照 dsalpha `_name_error`：`{code, reason, message}`（`name` 只在保留名时给）。
pub(crate) fn name_error(error: &WorkspaceNameError) -> ApiError {
    let reason = match error {
        WorkspaceNameError::Empty => "empty",
        WorkspaceNameError::Reserved { .. } => "reserved",
        WorkspaceNameError::TooLong => "too_long",
    };
    let mut detail = json!({
        "code": error.code(),
        "reason": reason,
        "message": error.message(),
    });
    if let WorkspaceNameError::Reserved { name } = error {
        detail["name"] = json!(name);
    }
    ApiError::Structured {
        status: StatusCode::BAD_REQUEST,
        message: error.message(),
        detail,
    }
}

/// 同一用户内目录名已存在 → 409 `workspace_name_taken`。
fn name_taken_error(name: &str) -> ApiError {
    ApiError::Structured {
        status: StatusCode::CONFLICT,
        message: format!("工作区 `{name}` 已存在"),
        detail: json!({ "code": "workspace_name_taken", "name": name }),
    }
}

/// 校验目录名在同用户内没被占用（[`dir_name_key`] casefold 比较）。
///
/// 存储层还有一道唯一索引兜并发；这里先查一次是为了给出稳定的
/// `workspace_name_taken` 形状（存储层冲突只能给通用 409）。
pub(crate) async fn ensure_dir_name_free(
    state: &AppState,
    user_id: &str,
    dir_name: &str,
    exclude: Option<WorkspaceId>,
) -> Result<(), ApiError> {
    let key = dir_name_key(dir_name);
    let existing = state
        .stores
        .workspace
        .list(user_id, crate::routes::workspaces::MAX_OFFSET)
        .await?;
    if existing
        .iter()
        .any(|workspace| Some(workspace.id) != exclude && dir_name_key(&workspace.dir_name) == key)
    {
        return Err(name_taken_error(dir_name));
    }
    Ok(())
}

/// 新工作区落在哪台电脑上。
///
/// 三种情况（`docs/design/workspace-binding.md`）：
/// 1. 请求带了 `computer_id`：必须是该用户的机器，否则 404（不泄露存在性）；
/// 2. 不带：用户的 `is_primary` 电脑；
/// 3. 一台都没有：自动建一台（`ComputerStore` 让第一台成为主机器）。
///
/// **没有执行面的部署**（`state.sandbox` 为空：本地 / 测试）返回 `None`，
/// 不为了本地模式伪造一台电脑——"有执行面的部署必须有 `computer_id`"。
async fn pin_computer(
    state: &AppState,
    user_id: &str,
    requested: Option<&str>,
) -> Result<Option<ComputerId>, ApiError> {
    if let Some(raw) = requested {
        let Ok(computer_id) = raw.parse::<ComputerId>() else {
            return Err(ApiError::not_found_with(
                json!({ "code": "computer_not_found" }),
            ));
        };
        let Some(computer) = state
            .stores
            .computers
            .get(user_id, computer_id)
            .await
            .map_err(|err| computer_error(err.into()))?
        else {
            // 不存在与不属于自己同形：不泄露存在性。
            return Err(ApiError::not_found_with(
                json!({ "code": "computer_not_found" }),
            ));
        };
        return Ok(Some(computer.id));
    }
    // 没有 provider = 没有执行面：不绑定，也不建机器。
    if state.sandbox.is_none() {
        return Ok(None);
    }
    // 本地面（local）没有可创建的 VM：工作区直接落在宿主目录上，绑定一台机器
    // 只会得到 provider_unavailable（503）并让"建工作区"整体失败。
    if crate::sandbox::is_local_exec_surface(state) {
        return Ok(None);
    }
    let computers = state
        .stores
        .computers
        .list(user_id)
        .await
        .map_err(|err| computer_error(err.into()))?;
    if let Some(primary) = computers.iter().find(|computer| computer.is_primary) {
        return Ok(Some(primary.id));
    }
    // 一台都没有（或主机器被删了）：建一台。v1 没有机器数上限，只有 always-on
    // 配额；这里走 `ComputerService::create` 的同一套校验，不绕过它。
    let created = ComputerService::new(state)
        .create(user_id, CreateComputer::default())
        .await
        .map_err(computer_error)?;
    Ok(Some(created.id))
}

/// `ComputerError` → `ApiError`：跨模块错误沿用统一出口。
fn computer_error(error: crate::error::ComputerError) -> ApiError {
    use crate::error::ComputerError;
    match error {
        ComputerError::Api(error) => error,
        other => {
            let status = other.status();
            let detail = other.detail_json();
            let message = detail
                .get("code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("computer_error")
                .to_owned();
            ApiError::Structured {
                status,
                message,
                detail,
            }
        }
    }
}

fn normalize_description(raw: Option<String>) -> Result<Option<String>, ApiError> {
    match raw {
        None => Ok(None),
        Some(text) => {
            let text = text.trim().to_owned();
            if text.is_empty() {
                return Ok(None);
            }
            if text.chars().count() > MAX_DESCRIPTION_CHARS {
                return Err(ApiError::BadRequest(format!(
                    "description 超过 {MAX_DESCRIPTION_CHARS} 个字符"
                )));
            }
            Ok(Some(text))
        }
    }
}

/// 构造一个待落库的工作区：`root_path` 由服务端决定，时间戳由存储填。
pub(crate) fn new_workspace(
    state: &AppState,
    owner_id: &str,
    name: &str,
    description: Option<String>,
    access: WorkspaceAccess,
    dir_name: String,
    computer_id: Option<ComputerId>,
) -> Workspace {
    let id = WorkspaceId::now();
    Workspace {
        id,
        owner_id: owner_id.to_owned(),
        name: name.to_owned(),
        description,
        access,
        status: WorkspaceStatus::Ready,
        computer_id,
        root_path: state
            .workspace_root_parts(id, owner_id, &dir_name)
            .to_string_lossy()
            .into_owned(),
        dir_name,
        created_at: String::new(),
        updated_at: String::new(),
    }
}

// ---------------------------------------------------------------- CRUD

/// `GET /api/v1/workspaces`
///
/// 分页：`?limit=&offset=`。存储层只有 `limit`（没有 count 查询），所以这里
/// **按 `limit + offset` 取一页再切**，并只在真的知道总数时才回 `total`：
/// - 取回的行数 < `limit + offset` → 全表都在这页里，`total = 行数`，`offset` 一并给；
/// - 取回的行数 == `limit + offset` → 后面可能还有，**诚实省略** `total` / `offset`
///   （前端 `WorkspacesResponse.total` 本来就是可选的，见 P0 形状契约）。
///
/// 不为了凑一个 `total` 去数全表：那要多一次全表扫描，而且数出来的值会被并发写
/// 立刻作废。
pub async fn list_workspaces(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let offset = query.offset.unwrap_or(0).min(MAX_OFFSET);
    let window = state
        .stores
        .workspace
        .list(&principal.user_id, limit.saturating_add(offset))
        .await?;
    // 窗口没吃满 = 存储里就没有更多行了，此时窗口行数就是总数。
    let total = (window.len() < limit.saturating_add(offset)).then_some(window.len());
    let items: Vec<WorkspaceView> = window
        .iter()
        .skip(offset)
        .take(limit)
        .map(|workspace| view(&state, workspace))
        .collect();
    // 游标分页留到前端重写后统一做（`?after=` 现在没有调用点）。
    // `workspaces` 是 dsalpha `WorkspacesResponse` 的键（P0.0 形状契约），
    // `items` 是既有键（旧消费方），两个都给、内容是同一份。
    let mut body = json!({
        "items": &items,
        "workspaces": items,
        "next_cursor": null,
    });
    if let Some(total) = total {
        body["total"] = json!(total);
        body["offset"] = json!(offset);
    }
    Ok(Json(body))
}

/// `POST /api/v1/workspaces`
pub async fn create_workspace(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<CreateBody>,
) -> Result<Response, ApiError> {
    let name = checked_workspace_name(&body.name).map_err(|error| name_error(&error))?;
    // 名字规则已经校验过；这里取的是目录拼写（NFC / 替换 / 截断）。
    let dir_name = workspace_folder_name(&name).map_err(|error| name_error(&error))?;
    let description = normalize_description(body.description)?;
    let computer_id = pin_computer(&state, &principal.user_id, body.computer_id.as_deref()).await?;
    ensure_dir_name_free(&state, &principal.user_id, &dir_name, None).await?;
    let workspace = new_workspace(
        &state,
        &principal.user_id,
        &name,
        description,
        body.access.unwrap_or_default(),
        dir_name,
        computer_id,
    );
    let root = state.workspace_root(&workspace);
    ensure_dir(&root)?;

    let stored = match state.stores.workspace.create(workspace).await {
        Ok(stored) => stored,
        Err(err) => {
            // 元数据没建成，把刚建的空目录清掉（不留孤儿目录）。
            let _ = std::fs::remove_dir(&root);
            // 并发下两个请求可能同时通过预检：唯一索引拒绝的一方给 409
            // `workspace_name_taken`，而不是笼统的 "资源已存在"。
            if matches!(err, roostbot_store::StoreError::Conflict(_)) {
                return Err(name_taken_error(&root_name(&name)));
            }
            return Err(err.into());
        }
    };

    let location = format!("/api/v1/workspaces/{}", stored.id);
    let mut response = (StatusCode::CREATED, Json(view(&state, &stored))).into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&location).expect("location 是合法头值"),
    );
    Ok(response)
}

/// `GET /api/v1/workspaces/{workspace_id}`
pub async fn get_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<WorkspaceView>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    Ok(Json(view(&state, &workspace)))
}

/// `PUT /api/v1/workspaces/{workspace_id}`
///
/// 改名 = **改目录**（目录名就是名字的规范化拼写）：
/// 1. 算新 `dir_name`；同用户内 casefold 撞名 → 409 `workspace_name_taken`；
/// 2. Home 不允许改名 → 409 `home_immutable`；
/// 3. 有 running 回合 → 409 `workspace_busy`（目录正被读写）；
/// 4. **先挪目录、再写行**；写行失败把目录挪回去（顺序写在
///    `docs/design/workspace-binding.md`）。
pub async fn update_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<UpdateBody>,
) -> Result<Json<WorkspaceView>, ApiError> {
    let existing = workspace_for(&state, &principal, &workspace_id).await?;
    let name = checked_workspace_name(&body.name).map_err(|error| name_error(&error))?;
    let description = normalize_description(body.description)?;
    let access = body.access.unwrap_or(existing.access);

    // 名字没变：不碰目录，只改描述/权限。
    if name == existing.name {
        let updated = Workspace {
            description,
            access,
            ..existing
        };
        let stored = state.stores.workspace.update(updated).await?;
        return Ok(Json(view(&state, &stored)));
    }
    if existing.name == HOME_WORKSPACE_NAME {
        return Err(ApiError::Structured {
            status: StatusCode::CONFLICT,
            message: "Home 不允许改名".to_owned(),
            detail: json!({ "code": "home_immutable" }),
        });
    }

    let new_dir_name = workspace_folder_name(&name).map_err(|error| name_error(&error))?;
    let old_dir_name = dir_name_of(&existing);
    if new_dir_name == old_dir_name {
        // 只是大小写/空白/NFC 的拼写变化：目录名不变，不搬目录。
        let updated = Workspace {
            name,
            description,
            access,
            ..existing
        };
        let stored = state.stores.workspace.update(updated).await?;
        return Ok(Json(view(&state, &stored)));
    }

    ensure_dir_name_free(&state, &principal.user_id, &new_dir_name, Some(existing.id)).await?;
    if state
        .stores
        .thread
        .workspace_has_running_run(existing.id)
        .await?
    {
        return Err(ApiError::Structured {
            status: StatusCode::CONFLICT,
            message: "工作区有在跑的回合".to_owned(),
            detail: json!({ "code": "workspace_busy", "workspace_id": existing.id.to_string() }),
        });
    }
    // 迁移进行中也不改名：迁移按旧 `dir_name` 打包/落盘，改名会让它提交到
    // 一个已经不存在（或名字不对）的目录。两个目录动作不能交错。
    if state
        .stores
        .workspace
        .active_move(existing.id)
        .await?
        .is_some()
    {
        return Err(ApiError::Structured {
            status: StatusCode::CONFLICT,
            message: "工作区正在迁移".to_owned(),
            detail: json!({ "code": "workspace_busy", "workspace_id": existing.id.to_string() }),
        });
    }

    let old_root = state.workspace_root_parts(existing.id, &existing.owner_id, &old_dir_name);
    let new_root = state.workspace_root_parts(existing.id, &existing.owner_id, &new_dir_name);
    move_workspace_dir(&old_root, &new_root)?;

    let updated = Workspace {
        name,
        description,
        access,
        dir_name: new_dir_name,
        root_path: new_root.to_string_lossy().into_owned(),
        ..existing
    };
    match state.stores.workspace.update(updated).await {
        Ok(stored) => Ok(Json(view(&state, &stored))),
        Err(err) => {
            // 行没写成：把目录挪回旧名，避免"库里的名字与磁盘目录"错位。
            if let Err(rollback) = std::fs::rename(&new_root, &old_root) {
                tracing::error!(
                    workspace = %existing.id,
                    new = %new_root.display(),
                    old = %old_root.display(),
                    error = %rollback,
                    "改名回滚失败：目录留在新名下"
                );
            }
            Err(err.into())
        }
    }
}

/// 改名时移动目录：同机 `rename`；目标已存在时按撞名处理（不覆盖）。
///
/// 旧目录不存在（数据目录被清过）时只建新目录：没有文件要搬，不应该失败。
fn move_workspace_dir(old_root: &Path, new_root: &Path) -> Result<(), ApiError> {
    if !old_root.exists() {
        return ensure_dir(new_root);
    }
    if new_root.exists() {
        return Err(name_taken_error(&new_root_name(new_root)));
    }
    std::fs::rename(old_root, new_root).map_err(|error| {
        tracing::error!(
            old = %old_root.display(),
            new = %new_root.display(),
            %error,
            "工作区改名时移动目录失败"
        );
        ApiError::Internal("工作区目录改名失败".to_owned())
    })
}

/// 用于错误体的名字（`<data_dir>/workspaces/<dir_name>` 的最后一段）。
fn new_root_name(root: &Path) -> String {
    root.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

/// 用于错误体的名字：目录名的规范化拼写（与创建时的 `dir_name` 一致）。
fn root_name(name: &str) -> String {
    workspace_folder_name(name).unwrap_or_else(|_| name.to_owned())
}

/// `DELETE /api/v1/workspaces/{workspace_id}`
///
/// 只删元数据，**不删文件**：删目录不可回滚。文件清理由后续批次的垃圾回收做
/// （`root_path` 是服务端决定的，客户端也拿不到它）。
pub async fn delete_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    if !state
        .stores
        .workspace
        .delete(workspace.id, &principal.user_id)
        .await?
    {
        return Err(ApiError::NotFound("工作区不存在".to_owned()));
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------- home / quota

/// `GET /api/v1/workspaces/home`
///
/// 幂等：没有就建一间。并发由存储层保证一人一间
/// （Postgres 是 `workspaces_one_home_per_user` 部分唯一索引）。
pub async fn home_workspace(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<WorkspaceView>, ApiError> {
    // 目录按**存储返回的 id** 建：并发时只有一个 id 真正生效，
    // 失败那方的目录不会成为孤儿（逻辑在 `ensure_home_workspace` 里）。
    let stored = ensure_home_workspace(&state, &principal).await?;
    Ok(Json(view(&state, &stored)))
}

/// `GET /api/v1/workspaces/quota`
///
/// dsalpha `WorkspaceQuotaResponse` 的形状：**每个能力的计数配额 + 已用**，
/// 不是存储用量（存储用量在 `GET /computers/{id}/storage`）。
///
/// v1 没有平台订阅服务，所以 `performance` / `max` / `xlarge` / `computers`
/// 四个字段恒为 `null`——**没有来源就给 null，不编一个数**。`always_on` 有
/// 真实来源：`computers` 表里 `is_always_on` 的行数，上限由套餐档位决定
/// （与 `POST /computers/{id}/always-on` 的闸门是同一个函数，不会两处不一致）。
pub async fn workspace_quota(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let plan = plan_tier(&state, &principal).await;
    let used = state
        .stores
        .computers
        .count_always_on(&principal.user_id)
        .await
        .map_err(|err| ApiError::Internal(format!("读取 always-on 配额失败: {err}")))?;
    Ok(Json(json!({
        "performance": Value::Null,
        "max": Value::Null,
        "xlarge": Value::Null,
        "always_on": {
            "used": used,
            "limit": always_on_quota(plan),
        },
        "computers": Value::Null,
    })))
}

// ---------------------------------------------------------------- reorder

/// `POST /api/v1/workspaces/reorder`
///
/// 按数组下标整批写 `workspaces.position`（0 基）；不属于当前用户的 id 被忽略。
/// 列表接口的排序是 `position nulls last, updated_at desc`：没参与重排的
/// 工作区仍按"最近修改"排在后面。
///
/// 幂等：同一份 ids 重放结果相同；重复 id 只认第一次出现的位置。
pub async fn reorder_workspaces(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<ReorderBody>,
) -> Result<StatusCode, ApiError> {
    if body.ids.len() > MAX_REORDER_IDS {
        return Err(ApiError::BadRequest(format!(
            "一次最多重排 {MAX_REORDER_IDS} 个工作区"
        )));
    }
    let mut ids = Vec::with_capacity(body.ids.len());
    for raw in &body.ids {
        let id = parse_workspace_id(raw)?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    state
        .stores
        .workspace
        .reorder(&principal.user_id, &ids)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------- 身份裁剪（批次 6d）

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_agent::tool::ToolError;
    use roostbot_core::{Env, Settings};
    use roostbot_store::NewSkill;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::skills_fs::SKILL_FILE;

    /// `Principal` 从 token `alice` 派生出来的 user_id。
    const USER: &str = "user-alice";

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-botfs-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    /// 内存存储 + 独立 data_dir：记忆层是真实磁盘目录，测试之间互不干扰。
    async fn fixture() -> (AppState, Principal, Workspace) {
        let state = AppState::builder(settings(), None).build();
        let principal = Principal::new(USER);
        let workspace = ensure_home_workspace(&state, &principal)
            .await
            .expect("home 工作区应可创建");
        (state, principal, workspace)
    }

    fn scopes(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    /// 用**用户面**（全量挂载）种两条记忆：agent 面之后只应看见被授权的那层。
    async fn seed_memory(state: &AppState, principal: &Principal, workspace: &Workspace) {
        let full = workspace_composite_fs_full(state, principal, workspace).expect("全量文件系统");
        full.write_file(".agents/user/prefs.md", "用户记忆", true)
            .await
            .expect("写用户层");
        full.write_file(".agents/workspace/plan.md", "工作区记忆", true)
            .await
            .expect("写工作区层");
    }

    async fn list_names(fs: &Arc<dyn FileSystem>, path: &str) -> Vec<String> {
        fs.list_dir(path, 1)
            .await
            .expect("列目录")
            .entries
            .into_iter()
            .map(|entry| entry.path)
            .collect()
    }

    async fn create_skill(state: &AppState, name: &str, plugin: Option<&str>) {
        state
            .stores
            .skills
            .create(
                NewSkill::new(USER, None, name, format!("# {name}\n"))
                    .with_source_plugin(plugin.map(str::to_owned)),
            )
            .await
            .expect("建技能");
    }

    /// 1) `scopes = ["workspace"]`：用户层读 404、工作区层 200，父目录里不出现 `user`。
    #[tokio::test]
    async fn workspace_only_scope_hides_the_user_layer() {
        let (state, principal, workspace) = fixture().await;
        seed_memory(&state, &principal, &workspace).await;

        let fs = workspace_composite_fs(
            &state,
            &principal,
            &workspace,
            &scopes(&["workspace"]),
            None,
        )
        .expect("装配");

        assert_eq!(
            fs.read_file(".agents/workspace/plan.md", 1, None)
                .await
                .expect("工作区层应可读")
                .content,
            "工作区记忆"
        );
        let err = fs
            .read_file(".agents/user/prefs.md", 1, None)
            .await
            .expect_err("用户层读不到");
        assert!(
            matches!(err, ToolError::NotFound(_)),
            "读按 404（不泄露内容）: {err:?}"
        );
        assert_eq!(
            list_names(&fs, ".agents").await,
            vec!["skills", "workspace"]
        );
    }

    /// 2) `scopes = ["user", "workspace"]`：两层都可读。
    #[tokio::test]
    async fn both_scopes_expose_both_layers() {
        let (state, principal, workspace) = fixture().await;
        seed_memory(&state, &principal, &workspace).await;

        let fs = workspace_composite_fs(
            &state,
            &principal,
            &workspace,
            &scopes(&["user", "workspace"]),
            None,
        )
        .expect("装配");

        assert!(fs.read_file(".agents/user/prefs.md", 1, None).await.is_ok());
        assert!(
            fs.read_file(".agents/workspace/plan.md", 1, None)
                .await
                .is_ok()
        );
        assert_eq!(
            list_names(&fs, ".agents").await,
            vec!["skills", "user", "workspace"]
        );
    }

    /// 3) `scopes = []`：不限制（v1 兼容语义，存量 bot 与测试夹具靠它）。
    #[tokio::test]
    async fn empty_scopes_are_unrestricted_for_compatibility() {
        let (state, principal, workspace) = fixture().await;
        seed_memory(&state, &principal, &workspace).await;

        let fs = workspace_composite_fs(&state, &principal, &workspace, &[], None).expect("装配");
        assert!(fs.read_file(".agents/user/prefs.md", 1, None).await.is_ok());
        assert!(
            fs.read_file(".agents/workspace/plan.md", 1, None)
                .await
                .is_ok()
        );
    }

    /// 4) 写被禁的 scope → 403 `memory_scope_denied`（与 `write_denied` 区分开）。
    #[tokio::test]
    async fn writing_a_denied_scope_maps_to_403_memory_scope_denied() {
        let (state, principal, workspace) = fixture().await;
        let fs = workspace_composite_fs(
            &state,
            &principal,
            &workspace,
            &scopes(&["workspace"]),
            None,
        )
        .expect("装配");

        let err = fs
            .write_file(".agents/user/x.md", "x", true)
            .await
            .expect_err("被排除的层写不进");
        assert!(
            matches!(err, ToolError::MemoryScopeDenied(ref scope) if scope == "user"),
            "工具层要报范围: {err:?}"
        );

        let api = crate::routes::files::map_file_error(err);
        assert_eq!(api.status(), StatusCode::FORBIDDEN);
        let detail = api.detail_json();
        assert_eq!(detail["code"], "memory_scope_denied");
        assert_eq!(detail["scope"], "user");
    }

    /// 5) **HTTP `/memory/user/read` 不受 bot scopes 影响**：用户仍能读自己的记忆。
    ///
    /// 边界：scopes 是 agent 面的行为边界；记忆的授权边界是 principal。
    #[tokio::test]
    async fn http_memory_read_is_not_limited_by_bot_scopes() {
        let (state, principal, workspace) = fixture().await;
        seed_memory(&state, &principal, &workspace).await;

        let app = crate::router::router(state.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/memory/user/read?path=prefs.md")
                    .header("authorization", "Bearer alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        assert_eq!(json["content"], "用户记忆");

        // 边界另一边：同一个用户、只授权 workspace 的 agent 面读不到它。
        let scoped = workspace_composite_fs(
            &state,
            &principal,
            &workspace,
            &scopes(&["workspace"]),
            None,
        )
        .expect("装配");
        assert!(
            scoped
                .read_file(".agents/user/prefs.md", 1, None)
                .await
                .is_err()
        );
    }

    /// 6) `skills = ["a"]`：投影里只有 a（读 b 是 404）。
    #[tokio::test]
    async fn skill_whitelist_narrows_the_projection() {
        let (state, principal, workspace) = fixture().await;
        create_skill(&state, "a", None).await;
        create_skill(&state, "b", None).await;

        let allow = scopes(&["a"]);
        let fs = workspace_composite_fs(&state, &principal, &workspace, &[], Some(&allow))
            .expect("装配");

        assert_eq!(list_names(&fs, ".agents/skills").await, vec!["a"]);
        assert!(
            fs.read_file(&format!(".agents/skills/a/{SKILL_FILE}"), 1, None)
                .await
                .is_ok()
        );
        let err = fs
            .read_file(&format!(".agents/skills/b/{SKILL_FILE}"), 1, None)
            .await
            .expect_err("白名单外的技能不存在");
        assert!(matches!(err, ToolError::NotFound(_)), "{err:?}");
    }

    /// 6b) `skills = []` / `None`：全部**已启用**技能（向后兼容）。
    #[tokio::test]
    async fn empty_skill_whitelist_keeps_every_enabled_skill() {
        let (state, principal, workspace) = fixture().await;
        create_skill(&state, "a", None).await;
        create_skill(&state, "b", None).await;

        let empty: Vec<String> = Vec::new();
        let fs = workspace_composite_fs(&state, &principal, &workspace, &[], Some(&empty))
            .expect("装配");
        let names = list_names(&fs, ".agents/skills").await;
        assert!(
            names.contains(&"a".to_owned()) && names.contains(&"b".to_owned()),
            "{names:?}"
        );
        assert!(
            names.contains(&"market-watch".to_owned()),
            "空白名单要带上平台技能: {names:?}"
        );
        assert_eq!(
            names.len(),
            2 + crate::platform_skills::PLATFORM_SKILLS.len(),
            "用户技能 + 全部平台技能: {names:?}"
        );

        // `with_allowed` 把空列表归一到 None：与显式 None 同一个投影。
        let fs = workspace_composite_fs(&state, &principal, &workspace, &[], None).expect("装配");
        assert_eq!(list_names(&fs, ".agents/skills").await, names);
    }

    /// 6b-2) 平台技能的随包文件也挂进 `CompositeFs`：`scripts/` 与 `references/` 都能读。
    ///
    /// 这条走的是**装配好**的文件系统，不是 `SkillFs` 单测：`CompositeFs` 的路由表
    /// 若把 `.agents/skills` 指到别的后端，单测绿了模型照样读不到。
    #[tokio::test]
    async fn platform_skill_scripts_are_reachable_through_the_mount() {
        let (state, principal, workspace) = fixture().await;
        let skill = crate::platform_skills::PLATFORM_SKILLS
            .iter()
            .find(|skill| skill.files.iter().any(|(path, _)| path.contains('/')))
            .expect("至少要有一个多文件内置技能");
        let fs = workspace_composite_fs(&state, &principal, &workspace, &[], None).expect("装配");

        let entries = fs
            .list_dir(&format!(".agents/skills/{}", skill.name), 1)
            .await
            .expect("列平台技能目录")
            .entries;
        let names: Vec<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
        assert!(names.contains(&SKILL_FILE), "{names:?}");
        let subdir = skill
            .files
            .iter()
            .map(|(path, _)| *path)
            .find(|path| path.contains('/'))
            .expect("多文件技能要有子目录文件");
        let (dir, file) = subdir.split_once('/').expect("子目录文件");
        assert!(names.contains(&dir), "根下缺目录 {dir}: {names:?}");

        let children = fs
            .list_dir(&format!(".agents/skills/{}/{dir}", skill.name), 1)
            .await
            .expect("列子目录")
            .entries;
        assert!(
            children.iter().any(|entry| entry.path == file),
            "{dir} 里缺 {file}"
        );
        let read = fs
            .read_file(&format!(".agents/skills/{}/{subdir}", skill.name), 1, None)
            .await
            .expect("读随包文件");
        let expected = skill
            .files
            .iter()
            .find(|(path, _)| *path == subdir)
            .map(|(_, body)| *body)
            .expect("随包文件正文");
        assert_eq!(read.content, expected, "随包文件正文要能读到");
    }

    /// 6c) 白名单**不能**把停用的技能放出来（启停状态仍然优先）。
    #[tokio::test]
    async fn disabled_skill_stays_hidden_even_when_whitelisted() {
        let (state, principal, workspace) = fixture().await;
        create_skill(&state, "c", Some("plug")).await;
        state
            .stores
            .skills
            .set_enabled_by_source_plugin(USER, "plug", false)
            .await
            .expect("停用");

        let allow = scopes(&["c"]);
        let fs = workspace_composite_fs(&state, &principal, &workspace, &[], Some(&allow))
            .expect("装配");
        assert!(
            list_names(&fs, ".agents/skills").await.is_empty(),
            "停用的技能不该因为白名单出现"
        );
    }

    /// 7) 技能不进工具面：收窄投影**不会**改变 PTC SDK 导出的工具名。
    ///
    /// 技能是 `.agents/skills` 里的内容，不是工具；PTC 的 `read_file` / `list_dir`
    /// 经控制面 RPC 打到同一个 `SkillFs`，所以脚本侧"看得见哪些技能"与模型一致，
    /// 但 SDK 里没有"每个技能一个函数"这种东西。
    #[tokio::test]
    async fn skills_do_not_enter_the_tool_surface() {
        let (state, principal, workspace) = fixture().await;
        create_skill(&state, "a", None).await;
        create_skill(&state, "b", None).await;

        let allow = scopes(&["a"]);
        let narrowed = workspace_composite_fs(&state, &principal, &workspace, &[], Some(&allow))
            .expect("装配");
        let full = workspace_composite_fs_full(&state, &principal, &workspace).expect("全量");

        let tool_names = |fs: Arc<dyn FileSystem>| -> Vec<String> {
            let registry =
                roostbot_tools::with_fs_tools(roostbot_agent::tool::ToolRegistry::new(), fs);
            let mut names: Vec<String> =
                registry.specs().into_iter().map(|spec| spec.name).collect();
            names.sort();
            names
        };
        // 工具面与技能白名单无关：两棵树导出的都是同一组文件工具。
        assert_eq!(tool_names(narrowed), tool_names(full.clone()));
        assert_eq!(
            tool_names(full),
            vec![
                "edit_file",
                "glob",
                "grep",
                "list_dir",
                "read_file",
                "write_file"
            ]
        );
        // 而投影确实被收窄了（脚本经控制面读同一个 SkillFs，因此同样看不到 b）。
        let narrowed = workspace_composite_fs(&state, &principal, &workspace, &[], Some(&allow))
            .expect("装配");
        assert_eq!(list_names(&narrowed, ".agents/skills").await, vec!["a"]);
    }

    /// 11) 两个 bot 交替跑同一工作区：各自看到的挂载点不同（隔离）。
    #[tokio::test]
    async fn two_bots_on_the_same_workspace_see_different_mounts() {
        let (state, principal, workspace) = fixture().await;
        seed_memory(&state, &principal, &workspace).await;

        let user_bot =
            workspace_composite_fs(&state, &principal, &workspace, &scopes(&["user"]), None)
                .expect("装配 A");
        let workspace_bot = workspace_composite_fs(
            &state,
            &principal,
            &workspace,
            &scopes(&["workspace"]),
            None,
        )
        .expect("装配 B");

        // A：用户层可见、工作区层不可见。
        assert!(
            user_bot
                .read_file(".agents/user/prefs.md", 1, None)
                .await
                .is_ok()
        );
        assert!(
            matches!(
                user_bot
                    .read_file(".agents/workspace/plan.md", 1, None)
                    .await
                    .expect_err("A 不该看见工作区层"),
                ToolError::NotFound(_)
            ),
            "A 的工作区层应不可见"
        );
        // B：反过来。
        assert!(
            workspace_bot
                .read_file(".agents/workspace/plan.md", 1, None)
                .await
                .is_ok()
        );
        assert!(
            matches!(
                workspace_bot
                    .read_file(".agents/user/prefs.md", 1, None)
                    .await
                    .expect_err("B 不该看见用户层"),
                ToolError::NotFound(_)
            ),
            "B 的用户层应不可见"
        );
        // 写也各管各的：A 写不进工作区层。
        assert!(matches!(
            user_bot
                .write_file(".agents/workspace/x.md", "x", true)
                .await
                .expect_err("A 不该写工作区层"),
            ToolError::MemoryScopeDenied(ref scope) if scope == "workspace"
        ));
    }

    /// 12) 存量字段（空 scopes / 空 skills）行为不变：两层都可见、技能全量。
    #[tokio::test]
    async fn legacy_empty_fields_keep_the_previous_behaviour() {
        let (state, principal, workspace) = fixture().await;
        seed_memory(&state, &principal, &workspace).await;
        create_skill(&state, "a", None).await;

        let legacy =
            workspace_composite_fs(&state, &principal, &workspace, &[], Some(&[])).expect("装配");
        let full = workspace_composite_fs_full(&state, &principal, &workspace).expect("全量");

        for path in [
            ".agents/user/prefs.md",
            ".agents/workspace/plan.md",
            ".agents/skills/a/SKILL.md",
        ] {
            assert_eq!(
                legacy
                    .read_file(path, 1, None)
                    .await
                    .expect("legacy 可读")
                    .content,
                full.read_file(path, 1, None)
                    .await
                    .expect("全量可读")
                    .content,
                "{path} 的投影应与全量一致"
            );
        }
        assert_eq!(
            list_names(&legacy, ".agents").await,
            vec!["skills", "user", "workspace"]
        );
    }
}

#[cfg(test)]
mod quota_tests {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_core::{ComputerId, Env, Settings};
    use roostbot_store::{ComputerKind, NewComputer, ResourceTier};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    const USER: &str = "user-alice";

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-quota-{}", Uuid::now_v7())),
            market_base_url: None,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_disabled: false,
        }
    }

    fn state() -> AppState {
        AppState::builder(settings(), None).build()
    }

    async fn get(app: axum::Router, token: Option<&str>) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/workspaces/quota");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = app
            .oneshot(request.body(Body::empty()).expect("请求"))
            .await
            .expect("响应");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn add_computer(state: &AppState, always_on: bool) {
        state
            .stores
            .computers
            .create(NewComputer {
                id: ComputerId::now(),
                user_id: USER.to_owned(),
                kind: ComputerKind::Docker,
                name: format!("c-{}", Uuid::now_v7()),
                description: None,
                resource_tier: ResourceTier::Standard,
                is_always_on: always_on,
                os_platform: Some("linux".to_owned()),
                os_image: None,
                region: None,
                root_dir: "/workspace".to_owned(),
                provider_config: json!({}),
            })
            .await
            .expect("建电脑");
    }

    /// 1) 形状与 dsalpha `WorkspaceQuotaResponse` 一致：五个字段，缺来源的 null。
    #[tokio::test]
    async fn quota_shape_matches_dsalpha() {
        let app = crate::router::router(state());
        let (status, body) = get(app, Some("alice")).await;
        assert_eq!(status, StatusCode::OK);
        let object = body.as_object().expect("对象");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["always_on", "computers", "max", "performance", "xlarge"]
        );
        assert!(body["performance"].is_null());
        assert!(body["max"].is_null());
        assert!(body["xlarge"].is_null());
        assert!(body["computers"].is_null(), "v1 没有电脑计数配额来源");
        assert_eq!(body["always_on"]["used"], json!(0));
        assert_eq!(body["always_on"]["limit"], json!(always_on_quota(0)));
    }

    /// 2) 未授权 → 401。
    #[tokio::test]
    async fn quota_requires_a_bearer() {
        let app = crate::router::router(state());
        let (status, _) = get(app, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// 3) 已用数只算 always-on；上限跟套餐档位走（与 always-on 闸门同一个函数）。
    #[tokio::test]
    async fn quota_counts_always_on_against_the_plan_limit() {
        let state = state();
        add_computer(&state, true).await;
        add_computer(&state, false).await;
        state.stores.user.get_or_create(USER).await.expect("建用户");
        state
            .stores
            .user
            .set_plan_tier(USER, 2)
            .await
            .expect("升级套餐");
        let app = crate::router::router(state);
        let (status, body) = get(app, Some("alice")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["always_on"]["used"], json!(1), "非 always-on 不算");
        assert_eq!(body["always_on"]["limit"], json!(always_on_quota(2)));
    }
}
