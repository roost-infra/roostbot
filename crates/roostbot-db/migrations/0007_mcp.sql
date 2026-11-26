-- MCP 工作区级配置 + 密钥引用。
--
-- 规格见 docs/contracts/mcp.md §2。两条硬约束：
--   1. mcp_servers.env_refs / header_refs 只存 secret 名，**不存值**；
--   2. 值只在 mcp_vault_secrets 里以 ciphertext + fingerprint 存在，任何接口都不回显。
--
-- 0004 workspaces / 0005 users / 0006 artifacts 属于其它分支；本迁移按编号排在它们之后，
-- 合并后才能整体跑通（本分支单独执行会因 workspaces 表不存在而失败）。
create table mcp_servers (
    workspace_id uuid not null references workspaces (id) on delete cascade,
    name         text not null,                    -- 工作区内唯一
    -- 名字进 URL 路径，约束与 roostbot-api 的校验保持一致（应用层仍先校验，给出 400 对象体）。
    constraint mcp_servers_name_format
        check (name ~ '^[a-z0-9][a-z0-9_-]{0,63}$'),
    transport    text not null check (transport in ('stdio','sse','http')),
    -- stdio：
    command      text,
    args         jsonb not null default '[]'::jsonb,
    env_refs     jsonb not null default '[]'::jsonb,   -- 引用 vault 里的 secret 名，不存值
    -- sse/http：
    url          text,
    header_refs  jsonb not null default '[]'::jsonb,   -- 同样只存引用
    enabled      boolean not null default true,
    -- 发现结果缓存（tools_synced_at 超过 10 分钟或配置变更即失效，见契约 §4）
    tools        jsonb not null default '[]'::jsonb,
    tools_synced_at timestamptz,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    primary key (workspace_id, name),
    -- transport 与必填字段的一致性也写在库里：应用层漏判时不会落出"无法启动"的配置。
    constraint mcp_servers_transport_shape check (
        (transport = 'stdio' and command is not null)
        or (transport in ('sse','http') and url is not null)
    )
);

create table mcp_vault_secrets (
    workspace_id uuid not null references workspaces (id) on delete cascade,
    name         text not null,
    ciphertext   bytea not null,
    fingerprint  text not null,
    created_at   timestamptz not null default now(),
    primary key (workspace_id, name)
);
