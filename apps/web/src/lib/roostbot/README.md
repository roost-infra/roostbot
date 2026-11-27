# `lib/roostbot`：唯一的前端↔后端协议边界

**规矩只有一条：整个前端里，只有这个目录允许知道"我们的后端长什么样"。**

前端是从 dsalpha 的 `web/` 分支出来的（它的后端是 Python + LangGraph），
现在要跑在 roostbot 的 Rust 后端上。两者的差别集中在两处：

1. **流式协议**：dsalpha 的 SSE 事件是 `event: text_content / tool_call / …`；
   我们发的是 typed `Frame`（`{seq, notification: {item_started | item_delta | …}}`）。
2. **历史读取**：dsalpha 从 `/messages/replay` 拿 SSE；我们从 `GET /threads/{id}` 拿 items。

所以这一层做两件事，别的不做：

```
projectFrame.ts     我们的 Frame → 前端内部事件对象（processStreamEvent 认的那套）
projectHistory.ts   我们的 items → 前端内部 ChatMessage[]
endpoints.ts        路由常量：唯一写死我们 API 路径的地方
```

## 三条硬规则

1. **纯函数**：不查库、不发请求、不读全局状态。输入输出都是 JSON 形状。
2. **不做补偿**：需要的数据必须已经在我们的 item 里；缺就改后端，不在这里拼。
3. **不许扩散**：其它目录**不得**出现 `/api/v1/threads/…` 之类的路径字面量，
   一律从 `endpoints.ts` 取。

满足这三条之后，将来换 UI 框架、或者把这层独立成包，都只是搬一个目录。
