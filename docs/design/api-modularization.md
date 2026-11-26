# API 层模块化：路由自注册 + Stores 分组 + 模块级错误

> 问题：五个批次合并，每次 20–40 分钟解冲突，90% 集中在四个文件
> （`contract.rs` / `state.rs` / `error.rs` / `store/src/lib.rs`）。
> 本文是拆分方案，**批次 3（审批）合并后执行**——它正在改这四个文件。

---

## 1. 路由：每个模块自注册

### 现在

```rust
// contract.rs —— 342 条路由挤在一个 const 数组里，谁都要改
pub const ROUTES: &[Route] = &[
    route(Method::GET, "/health", || get(health::health)),
    route(Method::GET, "/api/v1/workspaces", || get(workspaces::list)),
    // … 340 条
];
```

### 改成

```rust
// routes/artifacts.rs —— 模块自己拥有路由表
pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/artifacts/{artifact_id}", || get(get_artifact)),
    route(Method::POST, "/api/v1/artifacts/{artifact_id}/publish", || post(publish)),
    // …
];

pub fn router() -> Router<AppState> {
    build(ROUTES)     // 复用同一张表，避免"注册了但 dump 不到"
}
```

```rust
// routes/mod.rs —— 唯一需要新增一行的地方
pub fn modules() -> Vec<Module> {
    vec![
        health::module(), models::module(), users::module(),
        workspaces::module(), files::module(), threads::module(),
        artifacts::module(), mcp::module(),
    ]
}
```

```rust
// contract.rs —— 退化成聚合器
pub fn declared() -> Vec<(Method, &'static str)> {
    modules().iter().flat_map(|m| m.routes().iter().map(|r| (r.method, r.path))).collect()
}
```

**收益**：新模块 = 新建一个文件 + 在 `modules()` 加一行。冲突面从"整个数组"降到"一行"。
**关键约束**：`ROUTES` 是 `--dump-routes` 与 `check-contract` 的唯一来源，**不允许**手写 `router()`
绕开它——否则契约清单会和实际路由漂移（这是我们花了大力气才建立的保证）。

---

## 2. `AppState`：Stores 分组 + builder

### 现在

每批都要在三处加东西：结构体字段、两个构造函数、`default_*_store` 函数。
批次 4/5 合并时，`state.rs` 冲突了两次。

### 改成

```rust
/// 所有存储的集合。**新模块只加这里的字段**，不再动 AppState 本体。
#[derive(Clone)]
pub struct Stores {
    pub thread: Arc<dyn ThreadStore>,
    pub workspace: Arc<dyn WorkspaceStore>,
    pub artifact: Arc<dyn ArtifactStore>,
    pub mcp: Arc<dyn McpStore>,
    pub user: Arc<dyn UserStore>,
    pub approval: Arc<dyn ApprovalStore>,
}

impl Stores {
    /// 唯一的"Pg 还是内存"判定点。
    fn from_settings(settings: &Settings, db: Option<&PgPool>) -> Self { … }
}
```

```rust
// builder：字段都自带默认，调用方只覆盖关心的那几个
AppState::builder(settings, db)
    .with_model_factory(fake_factory)      // 可选
    .with_artifact_source(fake_source)     // 可选
    .build()
```

现有 `AppState::new / with_admission / with_components / with_model_factory / with_artifacts`
保留为 `builder()` 的薄封装（测试在用，不必大改）。

**收益**：新模块只加 `Stores` 一个字段 + 一行 `from_settings`，比现在少改两处；
`AppState` 结构体本身不再被每批修改。

---

## 3. 错误：模块级 enum + 统一出口

### 现在

`ApiError` 一个巨型 enum：`ArtifactNotFound`、`PathInvalid`、`Structured`… 每批都往里加，
`status()` / `detail()` / `detail_json()` 三个 match 都要同步改（漏一个就编译错或行为不一致）。

### 改成

```rust
// error/artifact.rs
pub enum ArtifactError { NotFound(String), Forbidden, TooLarge { reason: &'static str } }

impl IntoResponse for ArtifactError {
    fn into_response(self) -> Response { /* 自带 status + detail 形状 */ }
}
```

```rust
// handler 直接返回模块错误
pub async fn get_artifact(..) -> Result<Json<Artifact>, ArtifactError> { … }
```

`ApiError` 只保留**跨模块**的那几个（`Unauthorized` / `Forbidden` / `Internal` / `ServiceUnavailable` /
`TooManyRequests`），并提供 `From<ArtifactError> for ApiError` 供混合返回的 handler 用。

**收益**：加错误不再改三处 match；模块错误自带响应语义，测试可以对单个模块测。

---

## 4. store crate：按模块分目录

```
crates/roostbot-store/src/
  lib.rs            // 只有 pub mod + 共享类型（StoreError、StoredThread）
  thread/{mod,memory,pg}.rs
  workspace/{mod,memory,pg}.rs
  artifact/{mod,memory,pg}.rs
  mcp/{mod,memory,pg}.rs
  user/{mod,memory,pg}.rs
  approval/{mod,memory,pg}.rs
```

`lib.rs` 每加一个模块只加一行 `pub mod approval;`。
`StoreError` 保持单一 enum（跨模块共用的 NotFound/Conflict/Unavailable），模块特有错误放进模块内。

---

## 5. 执行顺序（批次 3 合并后，约半天）

1. **先做路由自注册**（收益最大、风险最低）：纯机械搬移，`declared()` 的输出必须**逐字节不变**——
   用 `--dump-routes` 前后 diff 做验收。
2. 再做 `Stores` 分组 + builder：`state.store` → `state.stores.thread` 等字段重命名，
   `sed` 机械替换 + 编译错误驱动。
3. 再做错误拆分：从 `artifacts` 与 `mcp` 这两个错误变体最多的模块开始。
4. 最后拆 store 目录。

**验收**：`--dump-routes` 输出不变、`cargo test --workspace` 全绿、`check-contract` 缺口数字不变。

---

## 6. 不建议做的

| 想法 | 为什么不 |
|---|---|
| 用 `Extensions`/`AnyMap` 动态注册 store | 丢编译期类型检查，为省两行代价太大 |
| 用宏生成 `ROUTES` | 调试困难；显式数组已经够短 |
| 每个模块一个 crate | 编译期边界已经不缺（14 个 crate），再加会拖慢构建 |
| 现在就拆 | 批次 3 正在改这四个文件，等它合并 |
