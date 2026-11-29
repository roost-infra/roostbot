-- 批次 #173（ADR 0030）：A 股 P1-A 的历史落库。
--
-- push2ex 的池子接口**只给当天**（显式历史日期上游返回空池或错乱数据），
-- 所以「昨天 / 上周的涨停池」只能来自我们自己的库。两张表：
--
--   1. `ashare_limit_pool`：某个交易日某个池子的成员快照；
--   2. `ashare_sentiment_daily`：由四个池子算出来的当日情绪指标（前端不再二次推导）。
--
-- 为什么池子写入必须**整组替换**（同一 (pool_date, kind) 先删后写、单事务）：
-- 盘中池子成员会变动——10:00 在炸板池、14:00 回封进涨停池的股票，如果只按
-- (pool_date, kind, symbol) upsert，会同时留在两个池子里，封板率就自相矛盾。
-- 情绪行按 `pool_date` upsert（当日行随盘中刷新；历史行不再改）。
--
-- 字段单位与上游一致（ADR 决策 3）：金额是**元**；`change_pct` / `turnover_rate` /
-- `amplitude` 是**百分数**（`10.01` = +10.01%）；`seal_rate` / `promotion_rate` /
-- `yesterday_limit_up_premium` / `losing_effect` 是**小数**（`0.9085` = 90.85%）。
-- 缺失字段是 `null`，不补 0（上游 `-` 表示缺失）。
create table ashare_limit_pool (
    pool_date        date        not null,
    kind             text        not null check (kind in ('up', 'down', 'broken')),
    symbol           text        not null,
    name             text        not null,
    market           smallint,
    price            numeric,
    change_pct       numeric,
    amount           numeric,
    turnover_rate    numeric,
    float_market_cap numeric,
    total_market_cap numeric,
    boards           integer,
    first_seal_time  text,
    last_seal_time   text,
    seal_amount      numeric,
    broken_times     integer,
    limit_price      numeric,
    amplitude        numeric,
    pe_ratio         numeric,
    industry         text,
    limit_stat       jsonb,
    captured_at      timestamptz not null default now(),
    primary key (pool_date, kind, symbol)
);

-- 读某个池子的历史 / 校准最新交易日：
--   select … from ashare_limit_pool where kind = $1 and pool_date = $2;
create index ashare_limit_pool_kind_date on ashare_limit_pool (kind, pool_date desc);

-- 当日情绪：一行一天。`board_distribution` 是 [{boards, count}]（按 boards 升序）。
-- 判空指标（无昨日池 / 触板 0 家）落 `null`，不用 0 冒充。
create table ashare_sentiment_daily (
    pool_date                  date primary key,
    limit_up_count             integer not null,
    limit_down_count           integer not null,
    broken_count               integer not null,
    touched_count              integer not null,
    max_boards                 integer not null,
    board_distribution         jsonb   not null,
    seal_rate                  double precision,
    promotion_rate             double precision,
    yesterday_limit_up_premium double precision,
    losing_effect              double precision,
    yesterday_limit_up_count   integer,
    as_of                      timestamptz not null,
    stale                      boolean     not null default false,
    source                     text        not null,
    computed_at                timestamptz not null default now()
);

-- downgrade（sqlx 不做自动回滚，手工执行）：
--   drop table if exists ashare_sentiment_daily;
--   drop index if exists ashare_limit_pool_kind_date;
--   drop table if exists ashare_limit_pool;
