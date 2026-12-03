-- 插件安装即沙箱落地（ADR 0054）：包树清单 + 落地报告。
--
-- 插件安装从"纯 DB 写（fan-out 完就结束）"变成"把包摊进用户沙箱、跑 install /
-- start、再做一次真实的 tools/list"。这带来两个新的观察面，都挂在 `plugins` 行上：
--
-- 1. `package_manifest`：整棵包树的清单 `[{path,size,sha256}]`（**只存清单不存
--    字节**）。沙箱会被重建（docker recreate / 镜像换代），重建后必须能按同一份
--    树重新 stage，所以控制面另外把字节留在
--    `<data_dir>/plugin-packages/<user_id>/<plugin>/<content_hash>/`；列里只放索引，
--    否则 jsonb 里会躺着几十 MB 的包内容，`GET /plugins` 的每次列表都要拖着它。
--    `not null default '[]'`：0096 之前的旧行没有留过树，空清单就是这件事的诚实
--    表达，也让读路径不用多一个 `Option` 分叉。
-- 2. `provisioning`：最近一次沙箱落地的报告（ADR 0054 §4：每个 server 的终态 +
--    日志尾，写入前按 `[secret:…]` 脱敏）。`null` 必须是**独立**的一种状态——
--    "从没落地过"，与"落地过但失败了"（有报告、`status != ok`）语义不同，所以
--    不能用 `'{}'::jsonb` 当缺省。
--
-- 这两列都不是并发不变量（AGENTS.md 第 4 条那类）：安装事实的权威仍然是
-- `content_hash` / `components`；这两列是"落地观测"，多个请求同时重跑时以最后
-- 一次写完的报告为准，不做比较交换。

alter table plugins
    add column package_manifest jsonb not null default '[]'::jsonb;

alter table plugins
    add column provisioning jsonb;

comment on column plugins.package_manifest is
    '整棵插件包树的清单（[{path,size,sha256}]，不含字节；ADR 0054 §3）';

comment on column plugins.provisioning is
    '最近一次沙箱落地报告（null = 从没落地过；ADR 0054 §4）';

-- 降级（手工执行；回滚二进制前先删这两列，见 0057 的说明）：
--   alter table plugins drop column if exists provisioning;
--   alter table plugins drop column if exists package_manifest;
--   delete from _sqlx_migrations where version = 96;
