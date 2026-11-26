-- 行情 / 新闻代理缓存：只存**上游最近一次响应**，本服务不自建行情库。
--
-- 规格见 docs/contracts/market-data.md。两条不变量：
--   1. `key` 由「方法 + 上游路径 + 规范化 query（+ POST body 摘要）」生成，
--      同一个 key 只保留最新一条（`on conflict … do update`）；
--   2. `as_of` 是**上游数据的时间**（上游没给就用收到响应的时间），`expires_at`
--      是本层允许"新鲜"到的时刻。过期不等于删除：过期条目仍可作为 stale 回退，
--      但必须带 `as_of` 与 `stale: true`，绝不把旧数据伪装成新数据。
create table market_cache (
    key        text primary key,
    payload    jsonb not null,
    as_of      timestamptz not null,
    expires_at timestamptz not null
);

-- 过期清理 / 观测用；缓存是**派生数据**，删掉任何一行都只会多一次上游请求。
create index market_cache_expires_at on market_cache (expires_at);
