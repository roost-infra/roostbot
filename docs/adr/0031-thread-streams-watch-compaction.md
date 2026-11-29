# 0031：线程流 / watch / 手动压缩的兼容实现

> 结论：`/threads/{id}/messages/stream`、`/stream` 复用 `/events` 的帧与游标；
> `/watch` 用 1s 轮询 `latest_run`（持久化 run 账本）发既有 `watch_snapshot` /
> `workflow_started`；`/summarize`、`/offload` 写 Summary + Compaction 两条 item，
> item id 确定性派生保证幂等，快照校验与写在同一个事务里。
>
> 代价：watch 是轮询不是 pub/sub（最多 1s 延迟、每连接每秒一次存储读）；
> 摘要是确定性抽取，不是模型生成的语义摘要（省一次模型调用，语义弱一些）；
> 压缩写入多一次 `threads` 行锁。
>
> 何时重估：出现真正的报告回传队列时，把 watch 换成 pub/sub 通道；需要高质量
> 语义摘要时，把 `thread_compaction::summarize` 换成 `ModelCompactor`，失败仍回退
> 到抽取式文本。

## 背景

issue #203 要求补齐旧前端仍在调用的线程流 / watch / offload / summarize 与
`/ws/v1/market-data/aggregates/{market}`。仓库已有 `/events` SSE、`RunHub` 帧、
`ItemKind::Summary/Compaction` 与行情 WS；本批**只做适配，不新造协议**。

## 选择

- **流**：`messages/stream` 与 `stream?contract=v2` 直接挂到 `stream_events`。
  `last_event_id` / `cursors=run:<id>#<seq>` 都归一到既有的 `after` 游标；
  mux 的多 run 游标在单 run 流上退化为"该 run 的回放起点"，并且**只有游标里的
  run 与选中的 run 相同时才应用序号**（否则忽略，不能拿别的 run 的序号跳过帧）。
  选中的 run 必须先过归属校验：`run_thread(run_id)` 必须等于 URL 里的线程。
- **watch**：SSE 首帧 `watch_snapshot`（报告回传状态切片，本部署没有回传队列，
  `pending_report_back=false`），之后每秒读一次 `ThreadStore::latest_run`：
  账本里出现新 run 就发 `workflow_started{run_id}`。用**持久化账本**而不是
  "此刻 running"，两次 tick 之间起跑并结束的 run 也能补发；连接建立时已经
  结束的 run 不补发。轮询让多实例天然一致，不引入新通道。
- **压缩**：摘要是对当前上下文（最后一个 user 之前）的确定性抽取；两个 item
  用一次 `ThreadStore::append_compaction` 批量写。item id = sha256(thread, run,
  kind, 历史尾部) 的前 16 字节，并发重复请求落到同一主键，幂等由 `items`
  主键保证。写入事务先 `select … for update` 锁 `threads` 行（所有 item 写入都
  在同一行上分配 `next_seq`），再确认线程未软删、没有 running run、最新 run
  未变、历史尾部未变、历史**内容指纹**未变；任一不满足整批拒绝并 409
  `compaction_in_progress`。并发重复压缩的后到者据此回读幂等结果。
- **快照一致性**：`latest_run` 与历史尾部这两个校验令牌在读取历史**之前**采集；
  历史读取改用 `load_page` 分页直到最早一页。采集之后发生的任何写入都会让
  令牌过期，数据库校验因此拒绝写入（409），不会出现"摘要只覆盖前 5000 条、
  却把后面未被摘要的历史整段替换掉"。
- **内容指纹**：只比"最新 run + 尾部 id"挡不住 item 的**原地更新**（流式
  started → completed、`CommandOutput` 作业刷新、审批决定回写：id / seq / 尾部
  都不变、内容变了）。`history_fingerprint(items)` 对 `(id, turn, seq, status,
  kind)` 做稳定哈希；写入事务在锁内重读整条线程重算它，与快照值不一致就拒绝。

## 代价与边界

- 抽取式摘要保留可见文本片段，不保留工具结果的完整语义；需要语义摘要时再换模型。
- watch 的 1s 轮询是低频信号可接受的成本；连接断开即停；同一 tick 内连续完成
  多个 run 时只保证补发账本里最新的那个。
- 压缩写入会短暂持有 `threads` 行锁，与同线程的 item 写入串行化（本来就是
  `next_seq` 的串行点）；锁内还要重读整条线程算内容指纹，长线程上这一次
  手动压缩会多一遍全量读，换的是"基于旧内容的摘要绝不落库"。
- `/offload` 的 `next_summary` 如实为 `null`：本部署没有"下一次发送冷启动摘要"机制。

