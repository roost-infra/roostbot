# 0039：artifact 评论目标（destinations）与"立即发送"

> 结论：`GET /artifacts/{id}/destinations` 从空占位改成真实解析——有效 binding →
> `bound`，否则按 `other_preference.artifact_comment_destination`（`creator` / `beside`
> / `new`）；`creator` 来自新增的 `artifacts.origin_thread_id`（agent `publish_artifact`
> 时写入）。评论省略 `delivery`/`thread_id` 时按同一默认目标排队；"立即发送"由
> `POST /threads/{id}/messages` 的 `artifact_comment_ids` + `reading` 点名领取，
> 线程在跑时 409 `comments_unavailable`。
>
> 代价：新增一列 + 一个索引（`0090_artifact_origin_thread.sql`）；默认排队会显式写
> `thread_id`，这些评论走"显式排队"口径（不看已读），旧口径只留给显式
> `delivery=queued` 的调用方；"立即发送"在回合运行中不可用（收件箱只存文本）；
> `reading=file` 的"完整回答留在评论下"仍未实现（需要 agent 侧回写评论线程的工具）。
>
> 何时重估：收件箱支持评论/附件时，把点名投递也能进 steer/queue；agent 有
> 回写评论线程的工具时，补 `reading=file` 的评论下拆分；批次 9 接入外部发布
> 目标时，`destinations` 再加"外部目标"这一维（当前它只表示评论线程目标）。

## 背景

issue #239：设置页的"评论发送到"（`beside` / `creator` / `new`）此前只是存下来，
服务端 `GET /artifacts/{id}/destinations` 恒返回 `{configured:false, destinations:[]}`
（`docs/batches/batch-04-artifacts.md` 的 v1 取舍）。前端 `ArtifactDestinations`
（`apps/web/src/types/artifacts.ts`）已经写成 `default{rule,thread,workspace_id}` +
`bound`/`beside`/`creator`，文件查看器的默认目标完全来自服务端答案，所以"发送到"
实际上是空的。

## 选择

- **响应同给两代形状**：前端 `ArtifactDestinations`（`default` + 三个候选）是消费方；
  旧契约的 `artifact_id` / `configured` / `destinations` 保留（`destinations` =
  可用候选的去重列表），不为了新形状删旧键。`configured=false` = 没有任何可用
  目标线程，不是"接口还没配置"。
- **"可用"写在解析里，不写进 SQL**：属于调用方、未软删、且在该制品工作区或调用方
  Home（`home=true`）。别人 / 不可用的线程返回 `null`，不泄露标题；不引入新的
  目的地表——线程本身就是目标。
- **默认解析顺序**：binding 是显式动作，优先；偏好 `creator` 时 creator 不可用退
  `beside`（文件旁边有对话），再退 `new`；偏好 `beside` 时 beside 不可用退 `new`。
  `new` 的 `workspace_id` 是制品工作区。
- **creator 的来源是"记录生成者"**：`publish_artifact` 工具把当前线程写进
  `origin_thread_id`；HTTP 工作区发布没有线程上下文，保持 null（不猜）。复用已有
  记录且来源为空时补写一次，**不改写**更早的来源。
- **默认排队**：`POST /comments` 两个投递字段都没给时，用 destinations 的默认线程
  落 `delivery=queued, thread_id=…`；binding 可用就排 binding，偏好 `creator` 就排
  creator，其余保持旧口径（不写线程，靠"绑定的未读"领取）。显式字段 = 单条覆盖。
- **立即发送**：前端 Enter 设置 = `send` 时是先以 `note` 落评论、再带
  `artifact_comment_ids` + `reading` 发一条 chat。后端在**开新回合**的路径上点名
  领取（作者必须是调用方，`queued`/`note` 都收），置 `sent` + 已读后与排队评论同一
  落点注入（历史尾部 `[File comments]`）；`reading` 作为一句阅读位置提示进同一块。
  线程在跑时收件箱只存文本，带评论的 send 直接 409 `comments_unavailable`——
  不静默丢掉用户点名的评论（与图片 / 技能 while running 同一条理由）。
- **binding 写侧收口**：`PUT /binding` 先校验目标可用（别人的/已删 404
  `thread_not_found`；跨工作区且非 Home 409 `destination_unavailable`），并补上
  制品 writer 校验（此前只 load 不判归属）。

## 代价与边界

- 默认排队显式写 `thread_id` 后，这些评论走"显式排队"口径：已读不再阻止投递。
  这符合"排了队就该送"的语义；旧口径（不写 `thread_id`、绑定线程上未读才进队）
  保留给显式 `delivery=queued` 的调用方。
- 点名投递取不到评论（作者不符 / 已删 / 已送）时降级为"本轮不带评论"并 warn，
  与排队领取同一策略；前端的正常路径都是刚建的、自己写的评论。
- `reading` 只影响模型收到的提示（对话里给简短结论），不能真的把完整回答写进
  评论线程——那需要一个 agent 可调用的回写工具，见"何时重估"。
- 迁移 `0090` 只加列与索引，旧行 `origin_thread_id` 为 null；不可用的候选不会
  让 destinations 接口失败，只是退到 `new`。
