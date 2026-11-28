-- 内置 Bot 市场的安装 journal（迁移 0043）。
--
-- 目录是编进二进制的（`assets/bot-market/catalog.json`），这里只记录"谁把哪个
-- 模板的哪个版本装进了哪间工作区、生成了哪条 bot 行"。**append-only**：真相是
-- 安装时复制出来的那条 bot，journal 只是历史，所以不做 upsert、不允许改。
--
-- 归属过滤在 SQL 里（`user_id`），API 再按 `slug` / `user_id` 读；`created_at`
-- 倒序就是"最近安装"的顺序。bot 是**软删**（`deleted_at`），所以 `on delete
-- cascade` 平时不会触发；API 读到已删 bot 的 journal 行时负责过滤。
create table if not exists bot_market_installs (
    id           uuid primary key,
    user_id      text not null references users (id) on delete cascade,
    slug         text not null,
    version      text not null,
    workspace_id uuid not null references workspaces (id) on delete cascade,
    bot_id       uuid not null references bots (id) on delete cascade,
    created_at   timestamptz not null default now()
);

-- 我的安装列表（最近在前）与"这个模板装过没有"。
create index if not exists bot_market_installs_by_user
    on bot_market_installs (user_id, created_at desc);
create index if not exists bot_market_installs_by_slug
    on bot_market_installs (user_id, slug);

-- downgrade（sqlx 不做自动回滚，手工执行）：
--   drop table if exists bot_market_installs;
