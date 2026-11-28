-- 桌面会话（第一版：只做会话仲裁与截图，WS 传输在下一批）。
--
-- 语义（`crates/roostbot-api/src/desktop.rs`）：
--   * `role='view'` 可以多条并存；`role='control'` 每台机器**同时至多一条**；
--   * 接管 = 先把旧 control 置 `ended_at` / `end_reason='taken_over'`，再插新行；
--   * `last_activity_at` 是"空置"判定的唯一依据：control 超过 10 分钟没有活动
--     就由控制面惰性结束（`end_reason='idle_timeout'`），不靠后台线程；
--   * `ticket` 只存 SHA-256 十六进制：32 字节随机、TTL 60 秒、单次握手用，
--     即使库被读也拿不到可用的 token；
--   * 历史保留最近 50 条（查询侧 limit，不删行）。
--
-- 并发不变量（与内存实现对齐）：
--   1. `desktop_sessions_one_control`：部分唯一索引保证每台机器至多一条活跃 control，
--      并发两次 control 请求由数据库裁决（23505 → 409 `desktop_control_busy`）；
--   2. `end` 只结束还没结束的行（`ended_at is null`），重复释放幂等；
--   3. 归属过滤在 SQL 里（`computer_id` + `user_id` 由 computers 表保证），API 先
--      校验机器归属再按 `computer_id` 查，别人的机器 404。

create table if not exists desktop_sessions (
    session_id uuid primary key,
    computer_id uuid not null references computers (computer_id) on delete cascade,
    user_id text not null references users (id) on delete cascade,
    role text not null check (role in ('view', 'control')),
    started_at timestamptz not null default now(),
    last_activity_at timestamptz not null default now(),
    ended_at timestamptz,
    end_reason text,
    -- 32 字节随机 ticket 的 SHA-256（十六进制）。原文永不落库。
    ticket_hash text not null,
    ticket_expires_at timestamptz not null
);

-- 每台机器同时至多一个活跃 control。接管时旧的先结束，新的才插得进来。
create unique index if not exists desktop_sessions_one_control
    on desktop_sessions (computer_id)
    where role = 'control' and ended_at is null;

-- 历史（最近 50 条）与会话列表都按这台机器 + 开始时间倒序读。
create index if not exists desktop_sessions_by_computer
    on desktop_sessions (computer_id, started_at desc);

-- downgrade（sqlx 不做自动回滚，手工执行）：
--   drop table if exists desktop_sessions;
