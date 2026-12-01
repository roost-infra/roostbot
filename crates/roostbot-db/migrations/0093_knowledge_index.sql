-- 知识库派生索引（#107 P1，ADR 0051）。
--
-- **文件是唯一真相，这两张表只是可删可重建的派生索引。** 写入顺序永远是
-- 先落文件、再同步索引；索引失败不回滚文件（见 routes/knowledge.rs）。
--
-- 与 issue 里给出的形状相比有两处强制收口：
--   1. 两张表都带 `workspace_id` 并进主键。issue 只写了 `path`，但每个用户的
--      home 工作区都可以有 `entities/600519.md`，只按 path 做主键会跨工作区串数据
--      （AGENTS.md 第 4 条：并发/归属不变量写在数据库里）。
--   2. `knowledge_links` 用 `(workspace_id, from_path)` 外键级联到 notes：
--      源笔记删除时，它的出链自动消失，不会留下无主行。
--
-- `kind` 三种边：
--   - `wikilink`：`to_path` 是相对 knowledge/ 的 note 路径（带 `.md`）；
--   - `symbol`：`to_path` 是股票代码（如 `600519.SH`），来自 frontmatter.symbols；
--   - `sector`：`to_path` 是板块名（如 `白酒`），来自 frontmatter.sectors。

create table knowledge_notes (
    workspace_id uuid not null,
    -- 相对 knowledge/ 根目录，统一 `/` 分隔，例如 `entities/600519-贵州茅台.md`。
    path         text not null,
    title        text not null default '',
    type         text not null default 'note',
    frontmatter  jsonb not null default '{}'::jsonb,
    body         text not null default '',
    content_hash text not null,
    symbols      text[] not null default '{}',
    sectors      text[] not null default '{}',
    tags         text[] not null default '{}',
    updated_at   timestamptz not null default now(),
    primary key (workspace_id, path)
);

-- 最近笔记 / Dashboard recent。
create index knowledge_notes_by_updated
    on knowledge_notes (workspace_id, updated_at desc);

-- 按 symbol / sector 过滤（`GET /search?symbol=&sector=` 的索引用法）。
create index knowledge_notes_by_symbols
    on knowledge_notes using gin (symbols);
create index knowledge_notes_by_sectors
    on knowledge_notes using gin (sectors);

create table knowledge_links (
    workspace_id uuid not null,
    from_path    text not null,
    to_path      text not null,
    kind         text not null check (kind in ('wikilink', 'symbol', 'sector')),
    primary key (workspace_id, from_path, to_path, kind),
    foreign key (workspace_id, from_path)
        references knowledge_notes (workspace_id, path) on delete cascade
);

-- 反链：找“谁指向我”。
create index knowledge_links_by_target
    on knowledge_links (workspace_id, to_path, kind);
