-- 批次 12a：外部账号集成（微信 / OAuth / 连接应用）的凭据表。
--
-- 编号说明：本批占 0017（0015 批次 10、0016 批次 11、0018 批次 12b）。
--
-- 一张表服务三种集成，不变量都写在数据库里：
--   1. `unique (user_id, provider, account_ref)`：同一用户、同一 provider、
--      同一上游账号只留一行；重新绑定 / 重新授权走 `on conflict do update`，
--      不会长出第二条"半连接"记录；
--   2. 凭据只以 `ciphertext` 存在（由 `roostbot-api::secrets::SecretBox` 封装），
--      明文永不入库；`fingerprint` 只用于回显"有这把凭据"，不能还原明文；
--   3. `status` 的取值是状态机的全部状态：
--        pending      —— 扫码 ticket / device flow / Claude PKCE 的临时行
--        connected    —— 凭据可用
--        needs_reauth —— 上游拒绝过刷新（批次 12a 只读这个状态，不主动刷新）
--        expired      —— 凭据过期（保留行以便前端提示重新连接）
--      `pending` 行由流程完成或过期时删除，**不出现在账号列表里**；
--   4. `account_ref` 是上游账号的稳定引用（可以回显），不是凭据。
--
-- 安全底线：`ciphertext` 与 `fingerprint` 都不出现在任何响应里；API 只回
-- `account_ref` 与 `status`（见 `crates/roostbot-api/src/integrations/`）。
create table integration_accounts (
    id          uuid primary key,
    user_id     text not null references users (id) on delete cascade,
    provider    text not null,
    account_ref text not null,
    ciphertext  bytea not null,
    fingerprint text not null,
    status      text not null default 'connected'
        check (status in ('pending', 'connected', 'needs_reauth', 'expired')),
    -- 非机密的流程元数据：slug / alias / interval / next_poll_at / state。
    meta        jsonb not null default '{}'::jsonb,
    expires_at  timestamptz,
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now(),
    unique (user_id, provider, account_ref)
);

-- 列表按 provider 取；账号数量很小，不需要额外的 partial index。
create index integration_accounts_by_user
    on integration_accounts (user_id, provider, updated_at desc);
