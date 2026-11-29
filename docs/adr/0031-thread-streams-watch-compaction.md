# 0031：线程流 / watch / 手动压缩的兼容实现

> 结论：`/threads/{id}/messages/stream`、`/stream` 复用 `/events` 的帧与游标；
> `/watch` 用 1s 轮询 `running_run` 发既有 `watch_snapshot` / `workflow_started`；
> `/summarize`、`/offload` 写 Summary + Compaction 两条 item，item id 确定性派生保证幂等。
>
> 代价：watch 是轮询不是 pub/sub（最多 1s 延迟、每连接每秒一次存储读）；
> 摘要是确定性抽取，不是模型生成的语义摘要（省一次模型调用，语义弱一些）。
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
  mux 的多 run 游标在单 run 流上退化为"该 run 的回放起点"。
- **watch**：SSE 首帧 `watch_snapshot`（报告回传状态切片，本部署没有回传队列，
  `pending_report_back=false`），之后每秒读一次 `ThreadStore::running_run`，
  出现新 run 就发 `workflow_started{run_id}`。轮询让多实例天然一致，不引入新通道。
- **压缩**：摘要是对当前上下文（最后一个 user 之前）的确定性抽取；两个 item
  用一次 `ItemsUpserted` 批量写。item id = sha256(thread, run, kind, 历史尾部)
  的前 16 字节，并发重复请求落到同一主键，幂等由 `items` 主键保证。
  线程 running 时 409 `compaction_in_progress`，不写历史。

## 代价与边界

- 抽取式摘要保留可见文本片段，不保留工具结果的完整语义；需要语义摘要时再换模型。
- watch 的 1s 轮询是低频信号可接受的成本；连接断开即停。
- `/offload` 的 `next_summary` 如实为 `null`：本部署没有"下一次发送冷启动摘要"机制。
