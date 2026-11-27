-- MCP 第三方 OAuth：待授权 state + server 行上的加密 provider_config。
--
-- 设计取舍（docs/contracts/mcp.md §3.4）：
--   * **不新建凭据表**：OAuth 换来的 access/refresh token 与用户上传的
--     client secret 都是 `SecretBox`（AES-256-GCM）的密文，存在
--     `mcp_servers.provider_config.oauth` 里——server 行本身就是归属边界，
--     `DELETE .../oauth` 只清这个 JSON 的 token 字段，不删行；
--   * 密文之外的唯一列是待授权 state：它带**过期时间**、**单次消费**，
--     由 `claim_pending_oauth` 用一条 UPDATE 原子认领（防 CSRF、防重放）；
--   * provider_config 只对 `scope='user'` 的行有意义；工作区级行保持 {}。

alter table mcp_servers
    add column provider_config jsonb not null default '{}'::jsonb;

alter table mcp_servers
    add constraint mcp_servers_provider_config_object
        check (jsonb_typeof(provider_config) = 'object');

-- 待授权 state。主键即 state（32 字节随机、URL-safe）：
--   * `expires_at` 由 API 写入（STATE_TTL 600s），过期后认领直接失败；
--   * `consumed_at` 是单次认领标记：回调只允许成功换一次 code；
--   * `code_verifier` 是 PKCE 原文（短命、一次性，不是凭据），与 state 同生命周期。
--
-- 不建外键：pending 只是"正在进行的流程"，server 被删时回调应当回
-- `mcp_server_not_found`，而不是让一行脏数据把删 server 的事务拖失败。
create table mcp_oauth_pending (
    state         text primary key,
    user_id       text not null,
    server_name   text not null,
    redirect_uri  text not null,
    return_to     text,
    code_verifier text not null,
    created_at    timestamptz not null default now(),
    expires_at    timestamptz not null,
    consumed_at   timestamptz
);

-- 回收 / 观测过期流程（认证路径只按主键查，这条给清理任务用）。
create index mcp_oauth_pending_expiry on mcp_oauth_pending (expires_at);
