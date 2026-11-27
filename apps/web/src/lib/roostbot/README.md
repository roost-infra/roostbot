# `lib/roostbot`：唯一的前端↔后端协议边界

**规矩只有一条：整个前端里，只有这个目录允许知道"我们的后端长什么样"。**

前端是从 dsalpha 的 `web/` 分支出来的（它的后端是 Python + LangGraph），
现在要跑在 roostbot 的 Rust 后端上。两者的差别集中在两处：

1. **流式协议**：dsalpha 的 SSE 是命名事件（`event: message_chunk` /
   `tool_calls` / …，字段在 data 上）；我们发的是 typed `Frame`
   （`{run_id, thread_id, seq, type, …}` 平铺，`event:` 行就是通知类型名）。
2. **历史读取**：dsalpha 从 `/messages/replay` 拿 SSE；我们从
   `GET /threads/{id}` 拿 items。

所以这一层做一件事：**把我们的形状投影成前端状态机认的那套事件**：

```
frames.ts          我们的线上类型（Frame / Notification / Item），照抄 roostbot-protocol
events.ts          事件构造器：实时与历史共用的那一张形状表
projectFrame.ts    一帧 Frame → 0..n 个前端事件
projectHistory.ts  items → 与实时同一套事件序列（回放复用同一个 handler 链）
endpoints.ts       路由常量：唯一写死我们 API 路径的地方
```

`projectFrame` / `projectHistory` 的输出都是 `FrontendEvent`（`{event: 名字, …}`），
由 `utils/api/transport.ts` 的 `streamRoostbot` 和 `messages.ts` 喂给
`processStreamEvent` 那一侧。**不碰状态机、不碰渲染**。

## 三条硬规则

1. **纯函数**：不查库、不发请求、不读全局状态。输入输出都是 JSON 形状。
   （流级别的记忆——比如 `item_delta` 的 item 种类——留在 transport，不进投影。）
2. **不做补偿**：需要的数据必须已经在我们的 item 里；缺就改后端，不在这里拼。
3. **不许扩散**：其它目录**不得**出现 `/api/v1/threads/…` 之类的路径字面量，
   一律从 `endpoints.ts` 取。

满足这三条之后，将来换 UI 框架、或者把这层独立成包，都只是搬一个目录。
