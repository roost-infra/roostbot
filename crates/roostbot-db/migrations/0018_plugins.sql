-- 批次 12b：插件 / 页面插件 / 内容台状态（控制面三张表，一个文件一件事）。
--
-- 编号说明：0015 = 批次 10、0016 = 批次 11、0017 = 批次 12a；本批占 0018。
-- 三个并行批次各自分支先跑迁移，合并后按编号顺序执行，中间跳号对 sqlx 无影响。
--
-- 不变量（写在数据库里，AGENTS.md 第 4 条）：
--   1. 同一用户的插件名唯一 —— `unique (user_id, name)` 是权威，handler 的查重只是
--      为了让报错更早更具体（409 `plugin_exists`），不是安全边界；
--   2. 插件名必须匹配 `[a-z0-9-]{1,64}` —— check 约束与
--      `roostbot_store::PLUGIN_NAME_PATTERN` 同一份定义，非法名进不了库；
--   3. 页面插件 (user_id, plugin_id) 唯一 —— PATCH 是 upsert，靠唯一索引收敛到一行；
--   4. 内容台状态每用户**单行**（user_id 主键），不存在"多行取最新"的歧义。
--
-- 插件正文（tools / permissions / commands）整体存在 `manifest jsonb` 里：
-- schema 校验由 `roostbot_store::PluginManifest::parse` 在**落库前**全量完成
-- （仿 `routes/mcp.rs` 的 import：先校验后写，不允许半成品），
-- 数据库只额外把关"名字格式"这种一行就能表达的不变量。

create table plugins (
    id           uuid primary key,
    -- 插件属于用户（v1 的插件是用户级：路由里没有 workspace 段）。
    user_id      text not null,
    -- 预留：插件挂到工作区时非空。v1 恒为 null（没有能写入它的接口）。
    workspace_id uuid references workspaces (id) on delete cascade,
    name         text not null check (name ~ '^[a-z0-9-]{1,64}$'),
    version      text not null,
    description  text,
    -- 严格 schema 的清单本体（name/version/description/tools/commands/permissions）。
    manifest     jsonb not null,
    enabled      boolean not null default true,
    installed_at timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    unique (user_id, name)
);
create index plugins_by_user on plugins (user_id, installed_at desc);

-- 页面插件：把某个页面级插件挂到用户身上并记住开关 / 配置。
-- 与 `plugins` 不同：它**不要求** `plugins` 里先装过同名插件——页面插件是前端
-- 静态目录里的标识（`plugin_id`），不是用户上传的插件实例。
create table page_plugins (
    id         uuid primary key,
    user_id    text not null,
    plugin_id  text not null check (plugin_id ~ '^[a-z0-9-]{1,64}$'),
    enabled    boolean not null default false,
    config     jsonb not null default '{}'::jsonb,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now(),
    unique (user_id, plugin_id)
);

-- 内容台：v1 只持久化"状态"（单行 upsert）。
-- 生成 / 改写 / 发布流水线不在 v1（需要模型与发布通道），
-- 因此 `POST /content-desk/ops` 对所有 op 诚实回 400 `unsupported_op`，不伪造进度。
create table content_desk_state (
    user_id    text primary key,
    payload    jsonb not null default '{}'::jsonb,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now()
);
