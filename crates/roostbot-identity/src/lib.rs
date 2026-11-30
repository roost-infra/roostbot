//! 身份与租户边界：Supabase 兼容 JWT 校验、`Principal`、套餐等级读取。
//!
//! # 鉴权模式
//!
//! 配置了 JWKS（`SUPABASE_URL`，或显式 `ROOSTBOT_JWKS_URL` +
//! `ROOSTBOT_JWT_ISSUER`）时，`Authorization: Bearer` 走严格校验：
//!
//! 1. 从 JWKS 取 `kid` 对应公钥（RS256 / ES256；缓存 + TTL 刷新，
//!    未知 kid 强制刷新一次）；
//! 2. 校验签名与 `iss` / `aud` / `exp` / `sub`（`exp` 的时钟容差可配，
//!    ADR 0004 规定 session JWT 为 0）；
//! 3. 把 `sub` 作为 `user_id`，自定义 claim 里的 `org_id` / `roles`
//!    （顶层或 `app_metadata` / `user_metadata`）带进 [`Principal`]。
//!
//! 没配置 JWKS 时保持旧的**占位**语义（任意非空 Bearer → `user-<前缀>`），
//! 供 dev / OSS / 契约测试使用；`ROOSTBOT_ENV=prod` 下未配置 JWKS 则 fail closed。
//! 匿名入口只有显式 `ROOSTBOT_DEV_NO_AUTH=1`，且在 prod 下被忽略。
//!
//! 配置项与默认值见 [`config`] 的环境变量常量。org 的 Console resolve-user
//! 兜底解析随 #230 的 Console client 接入；本批只消费 JWT claim。

mod config;
mod jwks;
mod jwt;
mod principal;

pub use principal::{AuthError, OptionalPrincipal, Principal, bearer_from_headers, plan_tier};
