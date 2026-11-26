-- 批次 2b「用户中心（进阶）」：头像、持仓、自选股、线程事件流。
--
-- 设计原则与 0001 / 0005 一致：并发不变量写在数据库里（主键 / 外键 / 唯一约束 /
-- check），应用层只做翻译。三条硬约束直接落在这里：
--
--   1. **持仓不做估值。** 表里没有市价列，只有用户手填的 `shares` / `cost_basis`。
--      `market_value` / `unrealized_pnl` 由读取方在**有 `as_of` 的行情**时才算；
--      行情接入前（批次 8a）接口一律返回 null —— 绝不拿 `cost_basis` 冒充市价。
--      这也是 `shares` / `cost_basis` 用 double precision 而不是 numeric 的原因：
--      它们是展示用的用户输入，不是账本；v1 不做税务 / 会计精度。
--
--   2. **自选股 symbol 唯一。** `unique (watchlist_id, symbol)` 让重复添加被数据库
--      折叠成一行；API 把"冲突"翻译成**幂等 200**（不是 409），因为前端会乐观添加。
--
--   3. **头像只存相对路径。** `users.avatar_path` 是相对 `data_dir` 的
--      `avatars/<user_id>.<ext>`，`users.avatar_url` 是 API 路径
--      `/api/v1/users/<user_id>/avatar`。两者都不含宿主机目录：
--      部署路径不该写进客户端（也不该随数据迁移泄漏）。

alter table users add column avatar_path text;

-- 持仓：用户手填 / 导入的"我持有什么"，不来自券商 API（批次 12 的 connected-apps
-- 是另一件事）。同一用户同一 symbol 只允许一条：重复创建 → 409 `holding_exists`。
create table portfolio_holdings (
    id         uuid primary key,
    user_id    text not null references users (id) on delete cascade,
    symbol     text not null,
    shares     double precision not null check (shares > 0),
    cost_basis double precision not null check (cost_basis >= 0),
    currency   text not null default 'USD',
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now(),
    unique (user_id, symbol)
);
create index portfolio_holdings_by_user on portfolio_holdings (user_id, created_at);

-- 自选股列表本身也带 `position`：用户可以把"关注"和"长期跟踪"两组调换顺序。
create table watchlists (
    id         uuid primary key,
    user_id    text not null references users (id) on delete cascade,
    name       text not null,
    position   integer not null default 0,
    created_at timestamptz not null default now()
);
create index watchlists_by_user on watchlists (user_id, position, created_at);

create table watchlist_items (
    id           uuid primary key,
    watchlist_id uuid not null references watchlists (id) on delete cascade,
    symbol       text not null,
    position     integer not null default 0,
    note         text,
    created_at   timestamptz not null default now(),
    -- 幂等的权威：重复添加由索引折叠，API 回 200 且列表仍只有一条。
    unique (watchlist_id, symbol)
);
create index watchlist_items_by_watchlist on watchlist_items (watchlist_id, position, created_at);

-- 用户级变更流：`?after=<自增 id>` 分页，只返回本人的行。
--
-- `user_id` **故意不加 users 外键**：线程可以在用户还没调过 `GET /users/me`
-- 之前就被创建（`threads.user_id` 同样没有外键），加外键会让首访用户的
-- "线程创建"事件静默丢失。`thread_id` 有外键：事件描述的是已存在的线程。
create table thread_events (
    id         bigserial primary key,
    user_id    text not null,
    thread_id  uuid not null references threads (id) on delete cascade,
    kind       text not null check (kind in ('thread_created','turn_finished','thread_archived')),
    payload    jsonb not null default '{}'::jsonb,
    created_at timestamptz not null default now()
);
create index thread_events_by_user on thread_events (user_id, id);
