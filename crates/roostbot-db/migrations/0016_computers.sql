-- 批次 11：电脑（Computer）是一等对象（ADR 0014，契约 docs/contracts/computers.md §7）。
--
-- 关系：users → computers → workspaces → threads。工作区是机器里的一个目录
-- （`<root_dir>/<dir_name>`），一台机器挂多个工作区。
--
-- 并发不变量写在数据库里（ADR 0003）：
--   1. `unique (kind, provider_ref) where provider_ref is not null and status <> 'deleted'`
--      —— 一个供应商沙箱只绑一台机器；
--   2. `unique (user_id) where is_primary and status <> 'deleted'`
--      —— 每人恰好一台主机器；
--   3. 两个部分唯一索引都排除 `deleted`：tombstone 不占名额，否则用户下一次设主机器
--      必然 409（`deleted` 行若保留 `is_primary=true` 会永久占住名额）。
--
-- `workspaces.computer_id` 可空：null = 控制面本地（自托管/开发），文件走 `LocalFs`。
-- `on delete restrict` 是有意的：删机器必须先把工作区挪走（契约 §5）。
--
-- `last_error` 与 `description` 是契约实现要用的两列（§2.1 失败要留痕；§3.1 PATCH 支持
-- 改名/改描述）。契约 §7 的列表没有这两列，这里是**补充列**，不改变任何既有语义。
-- `provider_ref` / `provider_config` 是内部列：绝不出现在任何响应里（§2）。
create table computers (
    computer_id uuid primary key,
    user_id text not null references users (id) on delete cascade,
    kind text not null check (kind in ('docker','daytona','e2b','ssh')),
    provider_ref text,
    name text not null,
    description text,
    is_primary boolean not null default false,
    status text not null default 'creating'
        check (status in ('creating','starting','running','stopping','stopped','error','deleted')),
    resource_tier text not null default 'standard',
    is_always_on boolean not null default false,
    os_platform text,
    os_image text,
    region text,
    root_dir text not null default '/home/agent',
    provider_config jsonb not null default '{}'::jsonb,
    last_error text,
    last_activity_at timestamptz,
    stopped_at timestamptz,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now()
);

create unique index computers_kind_provider_ref on computers (kind, provider_ref)
    where provider_ref is not null and status <> 'deleted';
create unique index computers_one_primary_per_user on computers (user_id)
    where is_primary and status <> 'deleted';
create index computers_user_status on computers (user_id, status);
create index computers_always_on on computers (user_id) where is_always_on;
create index computers_status_activity on computers (status, last_activity_at);

-- 工作区落在哪台机器上；`dir_name` 是机器内的目录名（实际路径 = root_dir + dir_name）。
-- 回填：老行没有 computer_id（控制面本地），`dir_name` 取 root_path 的最后一段，
-- 这样"把本地工作区挪进一台机器"时目录名不用再猜。
alter table workspaces
    add column computer_id uuid references computers (computer_id) on delete restrict;
alter table workspaces add column dir_name text;
update workspaces
   set dir_name = split_part(root_path, '/', -1)
 where dir_name is null;
create index workspaces_by_computer on workspaces (computer_id)
    where computer_id is not null;

-- SSH 自带机（契约 §3.4）：用户的客户端密钥与一次性配对。
-- 私钥只以封存后的 `ciphertext` 存在（与 `user_api_keys` 同级，见
-- `crates/roostbot-api/src/secrets.rs`），指纹用于回显，公钥可以公开。
create table ssh_client_keys (
    user_id     text primary key references users (id) on delete cascade,
    ciphertext  bytea not null,
    fingerprint text not null,
    public_key  text not null,
    created_at  timestamptz not null default now()
);

create table ssh_pairings (
    token       text primary key,
    user_id     text not null references users (id) on delete cascade,
    status      text not null default 'pending'
                check (status in ('pending','connected','expired')),
    -- 首次信任的 host key 指纹；之后不一致 = 409 host_key_mismatch（防中间人）。
    host_fingerprint text,
    -- host / port / username 等连接信息（契约只钉了五列，这里用一个 jsonb 承载）。
    payload     jsonb not null default '{}'::jsonb,
    expires_at  timestamptz not null,
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now()
);
create index ssh_pairings_by_user on ssh_pairings (user_id, created_at desc);
