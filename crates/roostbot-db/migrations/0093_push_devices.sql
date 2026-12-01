-- 推送设备（issue #325，user-center 的 push devices）。
--
-- 移动端 / 浏览器注册推送 token；API 只在注册时见到明文 token，落库前由
-- `SecretBox`（AES-256-GCM）封装，响应永远只回指纹。
--
-- 不变量写在数据库里：
--   * `unique (user_id, token_sha256)`：同一用户同一 token 重复注册被折叠成
--     `on conflict do update`，幂等且不产生重复行；
--   * `token_sha256` 是**完整** SHA-256（64 hex），用于归属内查重；对外的
--     `fingerprint` 是 SecretBox 的短指纹，两者都不含明文；
--   * 删除按 `(id, user_id)`，越权与不存在同形（0 行受影响 → 404）。
--
-- 明文 token 与密文都不出现在任何响应里：`token_sealed` 只供将来的推送发送
-- 端解封使用。

create table push_devices (
    id           uuid primary key,
    user_id      text not null references users (id) on delete cascade,
    -- 完整 token 的 SHA-256（hex），只用于同一用户内的幂等判重。
    token_sha256 text not null,
    -- SecretBox 封装后的 token（v1:<nonce>:<ciphertext>），永不回显。
    token_sealed bytea not null,
    -- 对外展示 / 排障用的短指纹（sha256:<16 hex>）。
    fingerprint  text not null,
    platform     text not null default '',
    device_name  text not null default '',
    app_version  text not null default '',
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    unique (user_id, token_sha256)
);

create index push_devices_by_user on push_devices (user_id, created_at desc);
