# ADR 0031：模型 fallback 链与多 provider 兼容

- 状态：已接受
- 日期：2026-02-11
- 相关：issue #187、[ADR 0023](0023-thread-retry.md)（回合重试）、
  `docs/contracts/model-catalog.md`、`docs/contracts/model-layer.md`

## 结论

1. **降级链写在清单里**：`models.json` 的模型条目新增 `fallbacks: []`（catalog key
   列表，同 provider 在前跨 provider 在后由配置者自己排）。链**不传递**：候选集合
   恒等于 `[主模型] + 主模型的 fallbacks`，不递归展开候选自己的 fallbacks。
2. **切换发生在引擎内，不在 `Model` 实现里**：`Model::stream` 拿不到事件出口
   （`TurnCtx`），只有 `Engine` 能按顺序把 `model_fallback` 挤进 SSE。所以
   `Engine` 持有 `Vec<ModelSlot>`（主 + 候选），`stream_with_retry` 升级成
   「候选 × 退避重试」两重循环。
3. **只在可重试错误上降级**：`ModelError::is_retryable()`（429 / 5xx / 网络 /
   超时）才换模型。`Refused` / `ContextOverflow` / `Config` 换模型也是同一段
   上下文或同一个配置错误，只会重复烧钱。
4. **已经吐字就不再降级**：本回合已向前端发过任何增量（`TextDelta` /
   `Reasoning`）时，失败即终态。否则前端会看到两个模型的半句话拼在一起。
5. **`model_fallback` 是瞬时帧，不是持久化 item**：与 `model_retry` 同口径
   （`Notification` → SSE `event: model_fallback`），不改 item 形状。
6. **观测**：`Usage` 新增 `model`（本回合真正出活的那个模型 key）与 `fallbacks`
   （本回合降级次数）；telemetry 新增 `model_fallbacks_total{from,to}`。
7. **provider 家族分开**：「OpenAI 兼容」与「Anthropic 兼容」是两个适配器，
   由 `ProviderEntry.kind` 选择。**没有**用一套私有字段映射去兼容两家
   ——思考链、工具调用、usage 字段的差异硬塞进一个适配器必然漏字段。

## 设计点

### 为什么链在清单里，而不是在设置/请求里

`ThreadSettings.model` 存的是 **key**，改厂商模型名不动 key（见
`docs/contracts/model-catalog.md`）。降级链是「这个 key 跑不动时还能跑什么」，
属于部署对模型的理解（谁便宜、谁额度独立、谁上下文够大），不是用户每个回合
的选择。放进设置会让前端多一个选择器，且用户没法判断哪条链真的可用。

### 为什么 `Engine` 而不是 `FallbackModel` 包装

`Model` trait 只有 `complete` / `stream` / `label`，没有事件出口。包装器想发
`model_fallback` 就得多一条 channel 回传引擎，或者干脆在 API 层伪造事件
——两条路都把「事件顺序」和「引擎的 seq / usage」切开，容易出现
`model_fallback` 排在 `RunFinished` 之后。放进 `stream_with_retry` 里只有一个
事实来源：候选循环自己在切换**之前**发事件。

代价是 `Engine` 多一个 `Vec<ModelSlot>` 字段和一层循环。可接受：这个循环本来
就存在（退避重试），只是多了一层外层。

### 为什么每跳候选有自己的 `Arc<dyn Model>`

`TimedModel`（API 层）在 `spawn_run` 时刻绑定了 `provider` / `model_key` 两个
指标 label。如果降级后仍是同一个 `dyn Model` 句柄，`model_calls_total` /
`model_duration` 会全部记在主模型名下——降级观测就变成了假数据。所以链上每个
候选在 **API 层**各自包一层 `TimedModel`（各自的 provider/key），引擎只负责
挑一个调用。

### 校验：坏链 = 启动失败

`ModelCatalog::validate` 对每条 `fallbacks` 检查：目标 key **必须存在且可见**、
不得自引用、不得重复。违反任一条 → `CatalogError::Invalid` →
`apps/server` 启动失败（`load_catalog_strict`）。

原因：一条指向不存在 key 的链路，只有在主模型 429 的那一刻才会暴露，而那时
运维已经不在现场了。这与 `default` 指向不存在模型必须启动报错是同一条理由。

运行期解析仍然宽松：候选若因**套餐 / 密钥**不可用（`Locked` /
`KeyMissing` / `ProviderMissing`），跳过并 `warn!`，不让整条链起不来
——套餐是用户属性，密钥是部署的临时状态，都不该让回合直接失败。

### provider 家族：`kind` 字段

`ProviderEntry` 新增 `kind`（`openai_compat`（默认）| `anthropic_compat`）。
缺省是 OpenAI 兼容，所以旧清单不用改一个字。两家的 `reasoning` / `thinking`
字段不同（ADR 里不重复协议细节，见 `crates/roostbot-providers/src/anthropic.rs`
头部注释），适配器分开实现，`ProviderModelFactory` 只做分派。

### 凭据

不变：清单里只有 provider 段的 `api_key_env`，密钥在**请求时**从环境变量读。
`models.json` 里**永远**没有密钥字段，也没有 `api_key_env` 之外的凭据入口。
降级到另一个 provider 时用的是那个 provider 自己的 env 变量——所以「主模型
额度用尽 → 切到另一家」在配置上就是两个 provider 段。

## 代价 / 已知限制

- **上下文窗口仍是主模型的**：`RunStart.context_window` 只取主模型的
  `context_window`，压缩预算按它算。所以候选的窗口必须**不小于**主模型
  （降级到更小的窗口会在下一次调用撞 `ContextOverflow`，而 `ContextOverflow`
  不降级——那一步就白切了）。跨 provider 混不同窗口的链要自己保证这一点，
  或者干脆只链同窗口的模型。
- **历史回放看不到 `model_fallback`**：帧是瞬时的，`projectHistory` 只投影
  item，所以刷新后的线程里没有降级提示。**前端项目器
  `apps/web/src/lib/roostbot/projectFrame.ts` 目前显式丢弃这一帧**（`web/` 是
  契约，AGENTS 规则 1），所以服务端已经把事实送到 SSE，但随包的 Web 客户端
  还不会画出来。要真正显示需要一次前端改动（把它映射成
  `FrontendEvent`，`processStreamEvent.ts:588` 已经能消费）。
- **没有 HTTP 状态码**：`ModelError` 只带 `RetryReason`（有限 label），不带
  原始状态码，所以 `model_fallback.status_code` 恒为 `null`。要补就得给
  `ModelError` 加字段——那是另一件事，等计费/告警真的需要再说。
- **每跳候选各自享有完整的退避预算**：`max_model_retries` 是**每个候选**
  的上限，最坏情形总尝试次数是 `(1 + retries) × 链长`。链长建议 ≤ 2。

## 何时重估

- 前端开始消费 `model_fallback`（需要持久化 → 改成 item 或者加回放接口）；
- 出现「同一 provider 内按错误类型选不同模型」的需求（现在只按顺序）；
- 需要按 provider 独立预算（`max_model_retries` 变成每 provider 一个）；
- 降级链要从「静态清单」变成「按剩余额度动态排序」。
