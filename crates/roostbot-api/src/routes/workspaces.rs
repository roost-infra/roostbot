//! 工作区：CRUD + `home` + `quota`，以及文件接口共用的"取工作区 / 造文件系统"。
//!
//! 三条边界：
//! 1. **归属**：`workspace.owner_id` 必须等于 token 派生的 `user_id`；
//!    不匹配一律 404（不区分"不存在"与"无权查看"，避免探测）。
//! 2. **根目录**：`root_path` 由服务端按 `<data_dir>/workspaces/<id>` 算出来，
//!    请求体里没有这个字段，客户端无从影响。
//! 3. **权限**：`access` → `SandboxPolicy` 的映射只在 [`workspace_backend`] 一处做，
//!    文件接口不各自判断（否则迟早有一处漏判）。`.agents/*` 挂载点的写权限
//!    跟同一个 `access` 走，见 [`workspace_composite_fs`]。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use roostbot_core::WorkspaceId;
use roostbot_policy::SandboxPolicy;
use roostbot_protocol::workspace::{Workspace, WorkspaceAccess, WorkspaceQuota, WorkspaceStatus};
use roostbot_tools::{
    CompositeFs, FileSystem, FsLimits, LocalFs, Mount, SKILLS_PREFIX, USER_MEMORY_PREFIX,
    WORKSPACE_MEMORY_PREFIX,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::skills_fs::SkillFs;
use crate::state::AppState;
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
/// 名字与描述的长度上限：只是防呆，不是业务规则。
const MAX_NAME_CHARS: usize = 120;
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
    pub owner_id: String,
    pub name: String,
    pub description: Option<String>,
    pub access: WorkspaceAccess,
    pub status: WorkspaceStatus,
    pub root_path: String,
    pub quota: WorkspaceQuota,
    pub created_at: String,
    pub updated_at: String,
}

impl WorkspaceView {
    #[must_use]
    fn of(workspace: &Workspace) -> Self {
        Self {
            id: workspace.id,
            owner_id: workspace.owner_id.clone(),
            name: workspace.name.clone(),
            description: workspace.description.clone(),
            access: workspace.access,
            status: workspace.status,
            root_path: workspace.root_path.clone(),
            quota: WorkspaceQuota::default(),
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
        .workspace_root(workspace.id)
        .to_string_lossy()
        .into_owned();
    view
}

// ---------------------------------------------------------------- 请求体

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct CreateBody {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// 不传就是 `workspace_write`（默认能写自己的目录）。
    #[serde(default)]
    pub access: Option<WorkspaceAccess>,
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

/// 按 `access` 造**默认后端**；权限映射只有这一处。
pub(crate) fn workspace_backend(
    state: &AppState,
    workspace: &Workspace,
) -> Result<LocalFs, ApiError> {
    // 以服务端算出的路径为准，不信库里的旧值被外部改过的情况：
    // root_path 前缀必须就是 `<data_dir>/workspaces/`。
    let root = canonical_root(state, workspace)?;
    ensure_dir(&root)?;

    let policy = match workspace.access {
        WorkspaceAccess::ReadOnly => SandboxPolicy::ReadOnly {
            network_access: false,
        },
        // writable_roots 用 canonicalize 后的绝对路径：macOS 上 /var 会被解析成
        // /private/var，目标路径经 resolve() 后也是 canonical 形状。
        WorkspaceAccess::WorkspaceWrite => SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![root.to_string_lossy().into_owned()],
            network_access: false,
            excluded: Vec::new(),
        },
        WorkspaceAccess::Full => SandboxPolicy::DangerFullAccess,
    };
    Ok(LocalFs::new(root, policy))
}

/// 工作区文件系统 = 默认后端（工作区目录）+ `.agents/*` 挂载点。
///
/// **每请求按 principal 现场构造，禁止缓存进 `AppState`。** 这个组合绑定了
/// `user_id`（用户记忆的根、技能的作用域），跨请求复用会把一个用户的记忆
/// 读写给另一个用户——dsalpha 的源码注释专门警告过这一点
/// （`docs/design/memory.md` §2）。
pub(crate) fn workspace_composite_fs(
    state: &AppState,
    principal: &Principal,
    workspace: &Workspace,
) -> Result<Arc<dyn FileSystem>, ApiError> {
    let backend = workspace_backend(state, workspace)?;
    // `.agents/**` 的写权限跟工作区 `access` 一致：只读工作区里连记忆也不能写。
    let writable = !matches!(workspace.access, WorkspaceAccess::ReadOnly);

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
    // 挂载点后端的写权限不靠各自的 `SandboxPolicy`：它们的根在工作区之外，
    // 由 `CompositeFs::writable`（来自 `access`）统一判，避免两套判定漂移。
    let mounts = vec![
        Mount::new(
            USER_MEMORY_PREFIX,
            Arc::new(LocalFs::new(user_root, SandboxPolicy::DangerFullAccess)),
        )
        .with_limits(fs_limits),
        Mount::new(
            WORKSPACE_MEMORY_PREFIX,
            Arc::new(LocalFs::new(
                workspace_memory_root,
                SandboxPolicy::DangerFullAccess,
            )),
        )
        .with_limits(fs_limits),
        Mount::new(
            SKILLS_PREFIX,
            Arc::new(SkillFs::new(
                Arc::clone(&state.stores.skills),
                principal.user_id.clone(),
                Some(workspace.id),
            )),
        ),
    ];
    Ok(Arc::new(CompositeFs::new(
        Arc::new(backend),
        mounts,
        writable,
    )))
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
        "home",
        None,
        WorkspaceAccess::WorkspaceWrite,
    );
    let stored = state.stores.workspace.ensure_home(candidate).await?;
    ensure_dir(&state.workspace_root(stored.id))?;
    Ok(stored)
}

pub(crate) fn canonical_root(state: &AppState, workspace: &Workspace) -> Result<PathBuf, ApiError> {
    let root = PathBuf::from(&workspace.root_path);
    let expected = state.workspace_root(workspace.id);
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

pub(crate) fn normalize_name(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(ApiError::BadRequest("name 不能为空".to_owned()));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(ApiError::BadRequest(format!(
            "name 超过 {MAX_NAME_CHARS} 个字符"
        )));
    }
    Ok(name.to_owned())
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
) -> Workspace {
    let id = WorkspaceId::now();
    Workspace {
        id,
        owner_id: owner_id.to_owned(),
        name: name.to_owned(),
        description,
        access,
        status: WorkspaceStatus::Ready,
        root_path: state.workspace_root(id).to_string_lossy().into_owned(),
        created_at: String::new(),
        updated_at: String::new(),
    }
}

// ---------------------------------------------------------------- CRUD

/// `GET /api/v1/workspaces`
pub async fn list_workspaces(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let workspaces = state
        .stores
        .workspace
        .list(&principal.user_id, limit)
        .await?;
    let items: Vec<WorkspaceView> = workspaces
        .iter()
        .map(|workspace| view(&state, workspace))
        .collect();
    // 游标分页留到前端重写后统一做（`?after=` 现在没有调用点）。
    Ok(Json(json!({ "items": items, "next_cursor": null })))
}

/// `POST /api/v1/workspaces`
pub async fn create_workspace(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<CreateBody>,
) -> Result<Response, ApiError> {
    let name = normalize_name(&body.name)?;
    let description = normalize_description(body.description)?;
    let workspace = new_workspace(
        &state,
        &principal.user_id,
        &name,
        description,
        body.access.unwrap_or_default(),
    );
    let root = state.workspace_root(workspace.id);
    ensure_dir(&root)?;

    let stored = match state.stores.workspace.create(workspace).await {
        Ok(stored) => stored,
        Err(err) => {
            // 元数据没建成，把刚建的空目录清掉（不留孤儿目录）。
            let _ = std::fs::remove_dir(&root);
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
pub async fn update_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<UpdateBody>,
) -> Result<Json<WorkspaceView>, ApiError> {
    let existing = workspace_for(&state, &principal, &workspace_id).await?;
    let name = normalize_name(&body.name)?;
    let description = normalize_description(body.description)?;
    let updated = Workspace {
        name,
        description,
        access: body.access.unwrap_or(existing.access),
        ..existing
    };
    let stored = state.stores.workspace.update(updated).await?;
    Ok(Json(view(&state, &stored)))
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
