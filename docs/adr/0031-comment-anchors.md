# ADR 0031：评论锚点协议 + 排队评论进 chat（#198）

- 状态：**已定（Accepted）**
- 日期：2026-11-29
- 关联：#198、dsalpha PR #91、`docs/contracts/artifacts.md` §3.2、
  `crates/roostbot-store/src/artifact/anchor.rs`、
  `crates/roostbot-api/src/message_comments.rs`、迁移
  `crates/roostbot-db/migrations/0050_artifact_comment_anchor.sql`

## 背景

前端（`apps/web/src/pages/ChatAgent/components/viewers/comments/*`、
`types/artifacts.ts`）已经从 dsalpha 分叉了整套评论锚点协议：7 种
`ArtifactCommentAnchor`、`pageProtocol.ts` 的几何校验、`delivery: note | queued`、
以及"排队的评论在下一次 chat send 时带给 agent"。后端一直是
`CommentBody { body, version_seq }`：前端发来的 `anchor` 被 serde 丢弃，评论没有
位置，"这条评论指的是哪一行/哪一页/哪个单元格"永远到不了模型。

## 决定

1. **锚点的类型放在 `roostbot-store::artifact::anchor`**，不新建 crate。它是评论行
   的字段形状，存储层与 API 层都要用；放进 `roostbot-protocol` 会把它算进"跨进程
   可见形状"的破坏性变更面（协议 crate 目前只放 SSE/item/thread），而锚点只在
   制品 HTTP 面出现。
2. **逐 kind 的 `deny_unknown_fields` 结构体**，不是"一个宽结构体 + 手写查表"。
   前端用 `Only<T>` 把别的 kind 的字段标成 `never`，后端跟着拒绝才不会出现
   "`lines` 落进 `element`"这种静默漂移。
3. **数值字段用宽类型（`i64` / `f64`），范围在 `validate()` 里查**。否则
   `page: 0` 会变成 serde 的"类型不对"，错误码不是我们的 `invalid_anchor`。
4. **落库是 `anchor jsonb`，读回原样**：校验只发生在写入口；读侧不做二次解释，
   手写 SQL 写进的坏形状按"没有锚点"返回并记 warn（不让一条坏行把整页 500）。
5. **`delivery` 的默认值是 `queued`**：迁移前的评论没有这个字段，而旧行为就是
   "绑定了线程的制品上、没读的评论都在待发送队列里"。默认 `note` 会让所有老评论
   静默退出队列。
6. **排队评论的注入落点是"历史尾部的临时 user 消息"**（`[File comments] …`），
   **不是 issue 里写的 system**。system 是请求的第 0 条，改它等于整段前缀失效
   （ADR 0009 / `message_skills` 的同一套理由）；尾部消息既进上下文，又只影响尾部
   token，且不落 items（下一轮历史里没有它）。`[File comments]` 已进
   `roostbot-agent::prefix_diag::EPHEMERAL_MARKERS`。
7. **领取是存储层的一个原子动作**（`deliver_queued_comments`：选出 + 置 `sent` +
   记已读，`for update skip locked`）。所以并发两次 send 不会把同一批评论带两遍，
   也不需要在应用层加锁。
8. **队列只有一个口径**：`GET /threads/{id}/queued-comments` 与起跑时的领取都用
   `delivery = queued`（线程是自己排的那个，或没排线程而制品绑在这个线程上）+
   该用户未读。前端队列里看到的就是下一次 send 带走的。
9. **注入失败不拦回合**：领不到评论 / 查不到制品路径都只记 warn 并跳过。评论是
   附加上下文，不该让用户这句话发不出去（与 `sync_session_system` 的簿记失败同一
   条原则）。

## 代价

- 评论表多了 5 列 + 一个部分索引（`thread_id` 上的 `queued` 队列）。写路径多一次
  `artifact_comments` 校验：`thread_id` 有值时多查一次线程归属（404
  `thread_not_found`，不泄露存在性）。
- 一次 send 最多领 50 条评论，每条要查一次制品路径（N+1）。实际上排队评论通常
  1–3 条；真到 50 条说明用户在批量灌评论，那点查询不是瓶颈。
- **`delivery`/`thread_id`/`file_sha256`/`title` 的完整状态机没做**：`status`
  （open/resolved）、`resolved_at`、`number`、`path`、`read_through`、`unread`、
  `thread_title`、`thread_archived` 仍在前端 `ArtifactComment` 里为空
  （`contract/fixtures/artifact-comments.json` 的 `known_gaps` 记着）。PATCH 的
  `{status}` 请求仍被忽略。
- 前端 `sendChatMessageStream` 目前**不发** `artifact_comment_ids` / `reading`
  （`apps/web/src/pages/ChatAgent/utils/api/messages.ts` 只发
  `message/model/additional_context/mode`，本地测试还断言这几个键缺席）。所以
  "评论进 chat"走的是服务端按队列领取，而不是客户端点名；客户端点名（dsalpha 的
  `artifact_comment_ids`）留给前端接线，后端这次不做。

## CodeRabbit 第一轮 review 的处理（2026-11-29）

修掉的（都是成立的意见）：

- 排队评论只带根正文 → 现在把评论线程里的追问一起带进注入文本；只带根正文时
  模型会按早先的要求做事。
- `element` / `region` / `area` 的位置描述丢字段 → 现在给出 `path`、
  「第 N 页上的 M 个框」、区域覆盖的行号/路径。
- PATCH / 回复先写内容再校验投递 → 现在**先校验再写**，被拒的请求不留半条改动。
- 已读/已投递的评论 PATCH 回 `queued` 后永远送不出去 → 队列口径拆成两支：
  **显式排队**（评论自带 `thread_id`）只看 `delivery`，**老口径**（没写线程、
  制品绑定）才看未读。已读说的是"人看过"，不是"要不要送"。
- 领取时先置 `sent` 再单独查制品路径（那一步失败会吞掉评论）→ 路径在领取语句里
  join 出来，一次给全。
- `path: ""` 会被当成"给了 path" → 必填判断改成按**有效内容**（空串/空白算没给）。
- `area.rect` 只查四个分量在 0..=1，没查 `x+w` / `y+h` → 补上（与框同一条边界规则）。
- 单元格范围用元组比较，`A10:B2` 会被放过 → 行、列两个维度分别比较。
- 评论写侧的归属：`POST/PATCH/DELETE/回复` 现在要求制品在**调用方自己的工作区**
  里（工作区行不存在时放行，供测试与迁移种子用）。写评论等于往那个工作区的对话里
  塞话，写侧不该比读侧更宽。

第二轮 review（同一天）之后又补了两处：

- 追问不再"领取后单独查"：领取语句一次把 `artifact_comment_messages` 聚合出来。
  原来是"领取→置 sent→再查追问"，第二步失败会让模型只看到已经被追问撤销的旧
  要求，而评论已经不在队列里。
- 孤儿制品（工作区行不存在的制品）只在 **dev** 放行写入；生产里工作区行缺失
  视为制品不存在，不给"谁都能往孤儿制品写评论"开后门。

没改、且写明理由的：

- **审批续跑（park → resume）不会重新注入已领取的评论**。领取发生在起跑那一刻，
  续跑回合从落库的历史继续，而注入是临时消息（不落 items）。这是"临时尾部消息"
  这条设计选择的必然代价：要修就得把评论持久进 run（新增列 + 续跑回放），那是
  一次跨 `runs` 表与回合恢复流程的改动。评论本身仍在制品上（`delivery = sent`
  之后不会再排队），不会丢数据，只会让"批准之后那一轮"看不到它。真要修，见
  "何时重估"。
- **跨工作区排队只做提示，不做拒绝**：注入文本带上文件路径与评论人，但没有加
  "制品工作区必须等于线程工作区"的硬校验——同一用户的不同工作区之间发评论是
  前端既有的路径（聊天在 home、文件在项目工作区），硬拒会打断正常用法。队列的
  归属校验仍是"线程属于调用方"。

## 何时重估

- 当前端开始发 `artifact_comment_ids` 时：把"按队列领取"改成"按 ids 领取"，
  队列只用于 UI 展示（这时要重新审 8 的单一口径）。
- 需要评论的 resolve/reopen 与 `number` 序号时：那是评论生命周期的一整批，和锚点
  分开做。
- 如果 `picture`（region 框内图像）真的被前端的发送路径写进来（现在只有页面协议
  之外的 app 会写），要给它单独的体积上限与存储策略（现在按 2 MB 字符截断校验）。
- 需要"批准后续跑也看得到那条评论"时：把领取结果持久进 run（`runs.comment_ids`
  之类），续跑回放时重新注入。这是把"临时上下文"升级成"run 级事实"，动 `runs`
  表与回合恢复流程。
