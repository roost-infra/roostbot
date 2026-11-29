# 0031：工具图片进模型上下文（多模态 ImageCapture）

- 状态：接受（issue #191）
- 日期：2026-11-29
- 相关：`crates/roostbot-agent/src/image_capture.rs`、`crates/roostbot-api/src/mcp_direct.rs`

## 结论

工具结果里的图片（浏览器/桌面截图、`artifact type=image`、MCP `content` 的
`type=image` 块）由中间件 `ImageCapture` 按回合收集，在**下一次模型请求**里作为
一条追加的 user 消息（OpenAI 兼容 `image_url` content parts）发送；请求级注入，
不写回历史，因此不会每步重复发送。每回合按「最多 N 张 / 总字节上限」预算，
超限或模型不声明多模态时降级为「路径 + 说明」文字，不报错。实际送出的图片
数量/字节数写进 `Usage.image_count` / `Usage.image_bytes`。

Agent 层**不引入图片编解码依赖**：不做像素级缩放；需要缩小时由工具/上游提供
`thumbnail`，否则原图超限就只留路径。

## 代价

- 图片只在产生它的下一轮请求可见，后续轮次不重放（但路径/说明留在 tool result 里）。
- 模型能力靠 `Model::supports_images()` 显式声明；适配器漏报时按支持处理，
  文本模型可能收到一次 image part（与用户上传图片的既有行为一致）。
- 预算按 base64 解码后的近似字节数计算，不精确到压缩后大小。
- RPC 直连 MCP 的图片不再混在结果文本里：base64 被提升到 `ToolOutput.artifact`，
  模型文本只看到占位说明。

## 何时重估

- 需要真实像素缩放/质量压缩时：评估引入图片编解码依赖，或把缩放放到沙箱侧；
- 需要跨轮保留图片时：改成持久化 artifact + 引用，不再用请求级注入；
- 模型目录增加 `vision` 能力字段后：把 `supports_images` 从适配器默认值改为目录解析。
