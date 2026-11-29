-- 每日市场洞察（#202）：按用户缓存当日生成结果，幂等键防止重复调用模型。
--
-- 并发不变量写在数据库里（AGENTS.md 第 4 条）：
--   unique (user_id, generation_key) 是"同一用户同一天最多生成一次"的权威。
--   generate 先 insert 一行 status='generating' 抢占；第二个并发请求读到的
--   是同一行，直接返回已完成的缓存或 409，不会多烧一次模型。
--
-- 失败行保留（status='failed' + error），下一次 generate 可以 CAS 回
-- 'generating' 重试；完成的行情不因重试改变 id（前端仍按 id 轮询 / 打开详情）。
--
-- user_id 故意不加 users 外键：与 thread_events 同口径——洞察可以在用户
-- 还没调过 GET /users/me 之前生成，外键会让首访用户的生成静默失败。

create table market_insights (
    id             uuid primary key,
    user_id        text not null,
    kind           text not null,
    generation_key text not null,
    status         text not null check (status in ('generating', 'completed', 'failed')),
    headline       text not null default '',
    summary        text not null default '',
    topics         jsonb not null default '[]'::jsonb,
    content        jsonb not null default '[]'::jsonb,
    sources        jsonb not null default '[]'::jsonb,
    model          text,
    error          text,
    created_at     timestamptz not null default now(),
    completed_at   timestamptz,
    -- 幂等权威：同一用户同一 generation_key 只有一行。
    unique (user_id, generation_key)
);

-- today 列表：只取当前用户、当天的完成行，按时间倒序。
create index market_insights_by_user_created
    on market_insights (user_id, created_at desc);
