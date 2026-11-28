-- 图表标注：把 0020 的「每张图一条整包快照」改造成「每条标注一行」。
--
-- 语义变化（前端契约见 `apps/web/src/pages/MarketView/stores/chartAnnotationStore.ts`）：
--   * 一个图表实例是 `(workspace_id, chart_id)`，`chart_id = "{SYMBOL}:{timeframe}"`；
--   * 同一张图上可以有多条标注，每条一行，主键是 `annotation_id`（前端
--     `StoredAnnotation.annotation_id` 与 SSE remove/clear 的 id）；
--   * `payload` 是完整的可渲染标注（与前端 `StoredAnnotation` 同形），
--     `symbol` / `timeframe` 是把它归到图表实例的冗余列（列表过滤 + 分组用）。
--
-- 为什么在原表上改而不是新建表：`chart_annotations` 这个名字已经是 0020 的
-- 图表批注表，且没有生产数据依赖它的旧「整包快照」形状；新语义是同一功能的
-- 替代品，保留表名让仓储 / 迁移历史可读。
--
-- 并发不变量：写入按主键 `annotation_id` upsert（同一条标注重画 = 覆盖）；
-- 删除按 `(workspace_id, chart_id)` 限定，别人的工作区在 SQL 层就看不到。

-- 旧语义的「每个图表只有一条」唯一约束必须去掉：一张图现在有多行。
alter table chart_annotations
  drop constraint if exists chart_annotations_workspace_id_chart_id_key;

-- `id` 是 0020 的行 id；新契约叫 `annotation_id`（与前端 / SSE 一致）。
alter table chart_annotations rename column id to annotation_id;

-- 旧行是「整包快照」，与新逐条标注的 payload 形状不兼容；该接口此前没有
-- 前端消费者（前端只用新的 ?symbol= 形状），直接清掉避免把坏数据喂给图表。
delete from chart_annotations;

alter table chart_annotations
  add column symbol text not null,
  add column timeframe text not null;

-- 列表按图表实例过滤（`where workspace_id = $1 and chart_id = $2`）与
-- 按工作区全量（`where workspace_id = $1 order by chart_id`）都走它。
create index if not exists chart_annotations_by_chart
  on chart_annotations (workspace_id, chart_id);

-- downgrade（sqlx 不做自动回滚，手工执行）：
--   delete from chart_annotations;
--   drop index if exists chart_annotations_by_chart;
--   alter table chart_annotations
--     drop column timeframe,
--     drop column symbol;
--   alter table chart_annotations rename column annotation_id to id;
--   alter table chart_annotations
--     add constraint chart_annotations_workspace_id_chart_id_key
--     unique (workspace_id, chart_id);
