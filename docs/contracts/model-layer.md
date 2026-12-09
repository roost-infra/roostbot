# 模型层：用现成 SDK，只写薄映射

> 结论：**不自己实现厂商协议**。适配层 = SDK + 我们的 `Model` trait 映射，
> 每个 provider 家族 200–400 行，不是项目。
>
> 这一层在**控制面**（模型代理），不在容器里（见 `execution-placement.md` §6.2）。

---

## 1. 选型

| 家族 | 覆盖 | 推荐 SDK | 说明 |
|---|---|---|---|
| OpenAI 兼容 | DeepSeek / OpenRouter / xAI / Groq / Together / Ollama / vLLM | [`async-openai`](https://crates.io/crates/async-openai) `0.43` | 事实上标准；流式与工具调用都成熟 |
| Anthropic | Claude 直连 | [`anthropic-sdk`](https://crates.io/crates/anthropic-sdk) `0.1`（社区）或手写 | Messages API 与 OpenAI 差异大；手写约 300 行（HTTP + SSE） |
| 多厂商统一 | 20+ provider | [`rig-core`](https://crates.io/crates/rig-core) `0.47` | provider 抽象成熟，但**只取 provider 层，不要它的 agent loop** |

**已落地的策略（issue #187 之后）**：

1. **OpenAI 兼容**（`async-openai`）：`crates/roostbot-providers/src/openai.rs`。
   DeepSeek / OpenRouter / xAI / Ollama 都是它，一个适配器覆盖大半个市场。
2. **Anthropic 兼容**：`crates/roostbot-providers/src/anthropic.rs`，**手写**
   （`reqwest` + `eventsource-stream`，两者都已在依赖树里）。不引社区 SDK：
   Messages API 的差异是结构性的（`system` 是顶层字段、思维链是独立的
   `thinking` block、流式是带名字的 SSE 事件），而我们要的东西只占它的一小部分。
3. 清单里 `providers.<name>.kind` 决定用哪个适配器：`openai_compat`（缺省）/
   `anthropic_compat`。**不要**用一层字段转换把两家塞进同一个适配器——差异会
   被藏起来，出问题时最难定位的正是那层。
4. `rig-core` 仍是**可选**：如果后面要覆盖十家以上，用它替换前两个适配器，只换实现。

### provider 请求的超时（issue #187 之后）

共享的 `http_client()`（`crates/roostbot-providers/src/lib.rs`）默认开启两个超时：

| 环境变量 | 默认 | 含义 |
|---|---|---|
| `ROOSTBOT_PROVIDER_CONNECT_TIMEOUT_SECS` | 10 | TCP/TLS 建连超时 |
| `ROOSTBOT_PROVIDER_READ_TIMEOUT_SECS` | 300 | **空闲读**超时：多久没收到任何字节算超时 |

两者都支持 `0` 关闭。为什么必须有：没有任何超时时，"网关接受连接但不回响应头"会让
`send()` 永远挂着——既没有错误、也就没有 `Timeout` 分类，引擎的重试与降级链永远
不会触发。空闲读超时对长流是安全的：它只看"多久没收到字节"，不看总时长。

## 2. 我们的 `Model` trait 是唯一的耦合点

```rust
#[async_trait]
trait Model {
    async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, ModelError>;
}
```

`ModelRequest` / `ModelResponse` 是**我们自己的**类型（`roostbot-agent::model`），
不经 SDK 类型泄漏。适配器只做两件映射：

```
我们的 ModelRequest  →  SDK 请求（消息、工具 schema、温度、max_tokens）
SDK 响应/流           →  ModelResponse（文本、tool_calls、usage、finish_reason）
```

这样换 SDK 不动 loop，也不动线上契约。

## 3. SDK 帮我们做掉的事（别再自己写）

| 事项 | SDK 是否处理 |
|---|---|
| SSE 增量解析、`[DONE]` 结束 | ✅ |
| 流式工具调用**按 index 拼装**（增量 JSON 片段拼接） | ✅（async-openai 的 `ChatCompletionStream`） |
| 请求重试与超时 | ⚠️ 部分；重试策略我们自己在中间件里定（需要区分 429 / 5xx / 上下文超限） |
| 类型化的 tool schema 序列化 | ✅ |

## 4. 必须自己处理的五件事（SDK 不管）

| 事项 | 为什么必须自己做 |
|---|---|
| **usage 归一化** | 计费要求每个 token 都看得见；不同 provider 字段名与粒度不同（有的给 cache 读写分开计） |
| **reasoning 内容** | DeepSeek 的 `reasoning_content`、Anthropic 的 thinking block、OpenAI 的 reasoning summary，需要统一成一个 `reasoning` 字段。**写回条件**：OpenAI 兼容适配器在该字段非空时把它写回 assistant 的 `reasoning_content`（空串是 no-op，非思考模型请求体逐字节不变）；`HistoryProjection` 只把它留给带 `tool_calls` 的 assistant——DeepSeek 思考模式要求"以工具结果结尾"的请求里**每一条** `tool_calls` assistant 都带上它，缺一条整条 400，而纯文本回复带着它只是烧 token。步骤边界：不跨 `user`（换轮）、不跨 `ToolResult`（下一步）。该字段参与 `request_digest`；旧 transcript 全为 `null`，空值不写键，历史指纹不变。见 ADR 0055 |
| **prompt 缓存标记** | Anthropic 的 `cache_control` 断点、OpenAI 的自动缓存——前者必须透传原始 JSON，SDK 类型可能没暴露 |
| **错误映射** | `429` / `5xx` / `context_length_exceeded` / `content_filter` → 我们的 `ModelError`（`Upstream` / `ContextOverflow` / `Refused`） |
| **provider 专属字段** | 例如 `reasoning_effort`、`parallel_tool_calls`、`response_format`。留一个 `extra: serde_json::Value` 透传口，不要为每个字段加一个 Rust 字段 |
| **provider 不透明内容** | Anthropic 扩展思考的 `thinking` + `signature` 必须在下一次请求里**原样回放**（工具循环尤其如此）。放在 `Message::opaque` / `ModelResponse::opaque`（`ProviderOpaqueBlock`），不要混进 `content` / `reasoning` 正文；跨回合由 `ItemKind::ProviderOpaque` + `HistoryProjection` 恢复。见 ADR 0041 |

## 4.5 提示词缓存的字段与开关

模型层会**按 provider 决定**是否在请求里加缓存相关字段。默认开，都能关：

| provider | 请求字段 | 关闭 |
|---|---|---|
| Anthropic 兼容 | `cache_control: {type: "ephemeral"}` 断点（system / 最后一个工具 / 消息尾，合计 ≤4） | `ROOSTBOT_ANTHROPIC_PROMPT_CACHE=0\|false\|no\|off` |
| OpenAI 兼容 | `prompt_cache_key`（前缀指纹 `sha256(model+system+tools)` 前 16 hex） | `ROOSTBOT_OPENAI_PROMPT_CACHE_KEY=0\|false\|no\|off` |

- 这两个字段**不影响响应形状**，也不进 `request_digest`（回放指纹只覆盖
  `system / messages / tools / temperature / max_output_tokens`），所以录制回放不受影响；
- 严格网关拒绝 `prompt_cache_key`（400）时，适配器去掉该字段重试一次并永久降级；
- 口径：`Usage.input_tokens` **含**命中部分（Anthropic 适配层已把
  `input + cache_read + cache_creation` 合成），所以 `cache_hit_ratio ≤ 1`。

## 5. 测试策略：录制回放

SDK 让"调真模型"变容易，但 CI 不能依赖网络与配额。做法：

1. **录制**：一次真实调用，把请求与完整响应（含流式分片）存成 fixture
   （`crates/roostbot-providers/fixtures/<provider>/<case>.jsonl`）。
2. **回放**：测试用 `ReplayModel` 读 fixture，逐片喂给 `Model` 适配器，断言：
   - `ModelResponse` 的文本与 tool_calls 正确；
   - `usage` 被记录下来；
   - 错误 case（429 / 上下文超限）映射到正确的 `ModelError`。
3. **合约测试**：同一份 fixture 喂给"真适配器"和"重放适配器"，输出必须一致。

这套 fixture 同时是**计费与回归的基线**——换了 SDK 版本，跑一遍就知道有没有破坏。

上面这层守的是**适配器映射**。完整回合的确定性回放走另一层：
`contract/transcripts/<name>.json` 在 `Model` trait 边界录制（请求、流式片段、
`ModelResponse`、usage），由 `ROOSTBOT_MODEL_MODE=replay` 选择 `TranscriptModel`。
transcript 缺失或请求指纹（system / messages / tools / 采样参数）不匹配时直接失败，
**不回退到网络**；录制用 `ROOSTBOT_MODEL_MODE=record`（见 ADR 0028 与 README
「Deterministic replay」）。

## 5.5 TLS 后端与容器要求（reqwest 0.13）

`async-openai 0.43` 依赖 `reqwest 0.13`，而 `reqwest/rustls` 在 0.13 里等于：

```text
rustls + aws-lc-rs + rustls-platform-verifier（系统信任库）
```

0.12 时代是 `ring + webpki-roots`。这个变化有两个部署后果，必须写进镜像要求：

| 后果 | 要求 |
|---|---|
| `rustls-platform-verifier` 用**系统信任库**；最小容器里没有 `/etc/ssl/certs` 会握手失败 | runner / workspace 镜像必须装 `ca-certificates`；或显式设 `SSL_CERT_FILE` |
| `aws-lc-rs` 需要 cmake/C 工具链（或预编译产物） | CI 与交叉编译镜像需带 `cmake` + `clang`；否则换回 `ring`（见下） |

**如果某天 aws-lc-rs 成为构建负担**，替代路径是 `rustls-no-provider` + 自己 `install_default_provider(ring)`，
而不是退回 `native-tls`（那会把 openssl 拖进来，跨平台更糟）。

诊断口诀：**本地能连、容器里 TLS 失败 → 先查 CA bundle，再查 DNS。**

## 6. 与 loop 的分工

```
loop（roostbot-agent）
  └─ Model trait
       ├─ OpenAiCompatModel   ← async-openai
       ├─ AnthropicModel      ← anthropic-sdk 或手写
       └─ ReplayModel         ← 测试用，读 fixture
```

loop 不知道 provider 是谁；适配器不知道回合、工具、审批。**唯一的共享是 `ModelRequest/Response`。**

## 7. 对"先做 loop 切片"的影响

原来估的"一个真实模型适配"从**写协议**降级成**接 SDK + 写映射**：

| 原计划 | 现在 |
|---|---|
| 手写 OpenAI/Anthropic 客户端、SSE 解析、工具调用拼装 | 引 SDK，写 200–400 行映射 |
| 时间 ~1 周 | 时间 ~2–3 天（含 fixture 录制） |

节省下来的时间应该投入到**真正的风险点**：item 粒度、审批中断、压缩策略。
