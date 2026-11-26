-- 用户中心：资料、偏好、BYOK 密钥、交易权限。
--
-- 设计原则与 0001 / 0004 一致：并发不变量写在数据库里（主键 / 外键 / check），
-- 应用层只做翻译。几张表都以 JWT 的 `sub` 作为 `users.id`，不另发内部 id。
--
-- 安全底线（见 crates/roostbot-api/src/secrets.rs）：
--   `user_api_keys.ciphertext` 只存封装后的字节，明文永不入库；
--   `fingerprint` 是明文的截断 SHA-256，用于回显"有这把 key"，不能还原明文。
-- v1 的 `ciphertext` 是 base64 占位（`v0:` 前缀），不是加密；
-- 接 KMS 前不得把该列当成机密存储来宣传。

create table users (
    id          text primary key,              -- 来自 JWT sub
    display_name text,
    avatar_url  text,
    plan_tier   integer not null default 0,    -- 0 = 免费；>0 需订阅
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now()
);

create table user_preferences (
    user_id     text primary key references users (id) on delete cascade,
    payload     jsonb not null default '{}'::jsonb,
    updated_at  timestamptz not null default now()
);

create table user_api_keys (
    user_id     text not null references users (id) on delete cascade,
    provider    text not null,
    -- 只存密文与指纹；明文永不入库，也永不回显
    ciphertext  bytea not null,
    fingerprint text not null,
    created_at  timestamptz not null default now(),
    primary key (user_id, provider)
);

create table user_trading_permission (
    user_id     text primary key references users (id) on delete cascade,
    level       text not null default 'none' check (level in ('none','read','trade')),
    updated_at  timestamptz not null default now()
);
