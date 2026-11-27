-- 用户级 vault：一个用户的密钥，被他的**所有**工作区共享（dsalpha 的语义）。
--
-- 为什么从工作区级改成用户级（dsalpha 踩过的坑）：同一个人的两个工作区读同一份
-- 凭据时，工作区级的 vault 会让"A 工作区配过 GitHub token"在 B 工作区里不存在；
-- 用户级 server 是跨工作区的，它的 env_refs 更不可能只在一个工作区里成立。
-- 作用域越细，引用越容易在运行期解析失败，而用户根本不知道"密钥还分工作区"。
--
-- 表里同时保留 fingerprint：HTTP 契约的列表只回 `{name, fingerprint, created_at}`，
-- 不能为了算指纹去解密。指纹是**明文**的 SHA-256 前缀（`SecretBox::fingerprint`），
-- 与"收敛用的密文聚合指纹"是两件事，后者由 vault_snapshot 的一条 SQL 现算。
--
-- 上限 50 条：与 dsalpa 的 MAX_SECRETS_PER_USER 对齐。上限在存储层的事务里
-- （advisory lock + count）强制执行——SQL 约束没法表达"每 user 至多 N 行"。
create table user_vault_secrets (
    user_id     text not null,
    name        text not null,
    -- SecretBox 的封装输出（v1:<nonce>:<ct>；迁移期可能还有旧的 v0:）。
    -- 明文永不入库，任何接口都不回显密文。
    value       bytea not null,
    fingerprint text not null,
    description text not null default '',
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now(),
    primary key (user_id, name),
    -- 名字进 URL 路径 / env_refs，与 roostbot-api 的校验保持一致。
    constraint user_vault_secrets_name_format
        check (name ~ '^[A-Za-z_][A-Za-z0-9_.-]{0,63}$')
);

-- 迁移：工作区级 -> 用户级（按 workspaces.user_id 上卷）。
--
-- 同名冲突取 `created_at` 最新的一行（旧的 mcp_vault_secrets 只有 created_at，
-- 没有 updated_at）。旧表**保留**：迁移期内它仍是历史行的一份副本，本版本起
-- 不再读写它；确认无回滚需求后再由后续迁移删除（不要在同一条迁移里 drop，
-- 否则回滚 = 密钥全丢）。
insert into user_vault_secrets
    (user_id, name, value, fingerprint, description, created_at, updated_at)
select distinct on (w.user_id, s.name)
       w.user_id,
       s.name,
       s.ciphertext,
       s.fingerprint,
       '',
       s.created_at,
       s.created_at
from mcp_vault_secrets s
join workspaces w on w.id = s.workspace_id
order by w.user_id, s.name, s.created_at desc, s.workspace_id
on conflict (user_id, name) do nothing;
