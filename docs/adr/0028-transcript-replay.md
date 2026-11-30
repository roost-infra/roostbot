# ADR 0028：在 `Model` trait 边界录制 transcript 做确定性回放

- 状态：接受
- 日期：2026-11-29

## 背景

模型调用没有确定性回放：prompt、工具 schema、采样参数的变化只能靠线上观察或
真实 provider 冒烟。现有 `crates/roostbot-providers/fixtures/openai/*` 只覆盖
provider 的 SSE → `ModelResponse` 映射，回答不了"引擎在给定输入下会发出什么
items / 帧"。

## 决策

1. **录制点在 `Model` trait，不在 HTTP**：保存 `ModelRequest`、按到达顺序的
   流式片段、完整 `ModelResponse`（含 usage）。transcript 放
   `contract/transcripts/<name>.json`，与 `contract/` 里其它跨层契约放在一起。
2. **匹配用请求指纹**：对真正发给 provider 的 system / messages / tools /
   temperature / max_output_tokens 做 SHA-256。消息 uuid、时间戳、`reasoning`
   （不回传模型）不参与；正文、工具 schema、采样参数一改就失败，不"差不多就过"。
   `Message::opaque`（Anthropic thinking 签名，**真的会发给上游**）参与指纹；
   空数组不写键，所以没有 provider 不透明内容的旧 transcript 指纹不变。
3. **两条模式**：`ROOSTBOT_MODEL_MODE=record` 真实调用并追加写；
   `replay` 只读 transcript。**缺失 / 不匹配一律 `ModelError::Config`**，
   replay 不构造 provider client、不回退网络，目录解析也不需要 API key。
4. **三条固定链路进 CI**：普通回合 / 工具调用 / 审批中断；专用 `replay` job
   不需要 key。断言到 `roostbot-wire` 之后的行为——items 与帧形状——而不是
   只看响应文本。
5. **引擎行为 fixture 与真实录制分开**：提交的三份由 `ScriptedModel` 生成
   （`regenerate_transcripts`），保证 CI 稳定；真实 provider 链路用 record 模式录。

## 代价

- transcript 存的是我们的 `ModelResponse`，provider 适配器自身的变化（SDK 升级、
  字段映射）不被它覆盖——那部分继续由 `fixtures/openai/*` 守。
- 指纹忽略 uuid / 时间戳，意味着"只有 id 变了"不会被发现（这是有意的）；
  但真实输入变化必须重录，prompt diff 会直接体现在 transcript diff 里。
- 录制按文件改写，多个实例同时录同一个文件会互相覆盖；录制是开发工具，
  一次录一条链路。
- 多回合回放目前每次构建模型都从头消费；跨回合连续回放需要共享游标（未做）。

## 何时重估

- 出现第二家 provider 家族、且需要验证同一 transcript 在两家适配器上一致时：
  把录制点下移到 provider HTTP 层（原始字节 VCR），当前设计保留为高层测试。
- 需要在 CI 回放多回合会话时：给 `TranscriptModel` 加按名共享的进程级游标，
  或把 transcript 拆成"每回合一个文件"。
