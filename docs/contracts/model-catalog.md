# 模型目录：启动时加载清单，按套餐过滤，用户在线程里选

> 设计取自 dsalpha：
> - 清单 `src/llms/manifest/models.json`（108 条，其中 **77 条带 `tier`**）
> - 门槛判定 `src/server/services/llm/availability.py:254-290`
> - 前端选择器 `web/src/components/modelAccess/ModelPicker.tsx` + `web/src/hooks/useFilteredModels.ts`

---

## 1. dsalpha 的三层结构

```text
启动时：models.json (108) + providers.json  →  LLMFactory 单例
         每条模型带 tier 0..3、context、reasoning.efforts、compaction_profile

请求时：user.plan_tier  与  model.tier  比较
         availability.py: "if isinstance(tier, int) and await permits(tier): return True"

前端：GET /api/v1/models → ModelMetadataEntry[]
       useFilteredModels 按 access_type / tier / oauth_plans 过滤
```

关键点：**tier 是模型属性，不是配置文件的开关**。同一份清单可以服务多个套餐，
"哪些模型可见"由 `user.plan_tier >= model.tier` 在请求时算出来。

BYOK 例外：用户自带 key 的模型**不受 plan 限制**（`availability.py:261`：
"A provider the user holds a key or a subscription for is never gated by plan"）。

---

## 2. 我们的清单形状（v1 只取必需字段）

`models.json`（放仓库根，启动时加载；与 dsalpha 一样用 JSON，不引入 YAML 依赖）：

```jsonc
{
  "default": "echo",
  // 角色（issue #244）：不写 = 按回退规则展开，旧清单不用改一个字。
  "background": "deepseek-chat",   // 标题/摘要/记忆；空 = 跟随 default
  "compaction": "deepseek-chat",   // 上下文压缩；空 = 跟随 default（会话自己的模型）
  "fetch": "deepseek-chat",        // 抓取/检索类后台任务；空 = 跟随 background
  // 部署级降级候选：追加在每个模型自己的 fallbacks 之后，重复的只跑一次。
  "fallback": ["deepseek-reasoner"],
  "models": [
    {
      "key": "deepseek-v4.1-flash",       // 唯一键，ThreadSettings.model 存的就是它
      "display_name": "DeepSeek V4.1 Flash",
      "provider": "deepseek",             // → providers 段
      "model_id": "deepseek-chat",        // 厂商真实模型名
      "tier": 0,                          // 最低套餐；0 = 所有人可用
      "visible": true,
      "context_window": 128000,
      "reasoning_efforts": []             // 空 = 该模型没有推理档位（前端不渲染选择器）
    },
    {
      "key": "claude-opus-5-5",
      "display_name": "Claude Opus 5.5",
      "provider": "anthropic",
      "model_id": "claude-opus-5-5",
      "tier": 3,
      "visible": true,
      "context_window": 200000,
      "reasoning_efforts": ["low", "medium", "high"]
    },
    {
      "key": "deepseek-chat",
      "display_name": "DeepSeek Chat",
      "provider": "deepseek",
      "model_id": "deepseek-chat",
      "tier": 0,
      "visible": true,
      "context_window": 65536,
      "reasoning_efforts": [],
      // 降级链（issue #187 / ADR 0031）：主模型**可重试地**失败时按顺序尝试。
      // 候选必须是清单里存在且可见的 key，而且要指向**另一个上游模型**
      // （同一个 model_id 互备等于再打一次限流）；同 provider 排前面、窗口不小于
      // 主模型是配置者的责任——清单顺序就是尝试顺序。
      "fallbacks": ["claude-opus-5-5"]
    }
  ],
  "providers": {
    "deepseek": {
      // 服务端连接地址：只用于发请求，**永不**出现在 `/models` 响应里。
      "base_url": "https://api.deepseek.com/v1",
      // 可选：显式声明给客户端看的地址，才会进 provider_catalog。
      "client_base_url": "https://api.deepseek.com/v1",
      "api_key_env": "ROOSTBOT_DEEPSEEK_API_KEY"   // 密钥只从环境变量读，不进清单
    },
    "anthropic": {
      "base_url": "https://api.anthropic.com/v1",
      "api_key_env": "ROOSTBOT_ANTHROPIC_API_KEY",
      // 适配器家族：`openai_compat`（缺省）| `anthropic_compat`。
      // 两家的 reasoning/thinking、工具调用与 usage 形状**结构性地不同**，各有一个
      // 适配器（见 docs/contracts/model-layer.md §1）。
      "kind": "anthropic_compat"
    }
  }
}
```

### provider 目录元数据（issue #241）

`providers` 段同时是模型接入页 `provider_catalog` 的来源。除连接字段外，可选的
展示元数据**全部可省略**（旧清单不用改）：

| 字段 | 缺省 | 作用 |
|---|---|---|
| `display_name` | provider 名 | 接入页展示名 |
| `access_type` | `local` → `local`，其余 → `api_key` | 三组渲染：`api_key` / `coding_plan` / `local`（`oauth` 另走登录） |
| `byok_eligible` | 按 `access_type`（能存 key 的才 true） | 是否允许用户加自己的 key |
| `brand_key` | provider 名 | 同品牌 plan / region 的分组 |
| `region` | 省略 | 区内变体标记 |
| `sdk` | 按 `kind`（`openai` / `anthropic`） | 前端目录的协议名 |
| `models_from` | 省略（前端回退 `brand_key`） | 这个连接提供哪个 provider 的模型 |
| `dynamic_models` | 省略（前端当 false） | 服务器自己列模型；只在清单显式配置时出现 |
| `client_base_url` | 省略 | 显式声明给客户端看的连接地址；服务端 `base_url` 不进 `/models` |
| `group` / `group_display_name` / `category` | 省略 | 一个 brand 下多个 plan 时的选择器分组 |

`key_candidates` 由同一份配置生成：可 BYOK 的 provider（`api_key` / `coding_plan`
且 `byok_eligible`）各给 `{"slugs":[provider],"shared":[provider]}`；本部署的
`user_api_keys` 以 provider slug 为主键，没有跨 slug 共享的历史。`local` / `oauth`
不列。没有配置的接入方式（本部署没有 `coding_plan`）不返回假条目。

### 部署前必须核对的三件事

1. **provider 家族只有两个**：`openai_compat`（缺省）与 `anthropic_compat`
   （issue #187）。清单里放 Gemini 原生协议之类会**看起来能用、实际调不通**
   ——加 provider 必须先加适配器，并且 `kind` 与适配器一一对应。
2. **`base_url` 与 `model_id` 是部署事实**，不同部署的网关不同；默认值只是示例。
   改动只动 `models.json`，不动代码。
3. **`context_window` 影响压缩时机**：填小了会过早压缩（安全），填大了会等到撞墙才压（危险）。

三条硬约束（dsalpha 的教训）：

1. **密钥永不进清单**，清单里只放 `api_key_env` 变量名；
2. **`key` 是稳定标识**，改厂商模型名不动 `key`（否则老线程的历史选择会失效）；
3. **`visible: false` 保留在清单里**（灰度、下线中），只是不返回给前端。

### 降级链（issue #187 / ADR 0031）

`fallbacks` 是同一个清单里的 **catalog key 列表**，规则：

| 规则 | 行为 |
|---|---|
| 目标 key **不存在** | **启动失败**（`load_strict` → `bail!`），不是运行期才发现 |
| 目标 `visible: false` | 启动失败（前端选不到它，链也不该偷偷跑它） |
| 自引用 / 同一候选重复 | 启动失败（"切了几次"会变得不可解释） |
| 链**不传递** | 候选集合恒等于 `[自己] + 自己的 fallbacks`，不递归展开候选的链 |
| 候选在当前套餐 / 密钥下不可用 | **跳过并 WARN**，不影响主模型与其它候选 |
| 主模型解析失败（未知 / 套餐 / provider 约束） | 与没有降级链时**完全一致**的 400 |

运行时语义（`roostbot-agent::Engine`）：

- 只在**可重试**失败（429 / 5xx / 网络 / 超时）上降级；
  `Refused` / `ContextOverflow` / `Config` 直接失败（换模型也是同一段上下文或同一个配置错误）；
- 每跳候选各有自己的退避重试预算（`max_model_retries`），整条链的最坏尝试次数是
  `(1 + retries) × 链长`，所以链长建议 ≤ 2；
- 本步已经向前端吐过增量时**不再降级**（否则两个模型的半句话会拼在一起）；
- 整条链都失败 → 与降级引入前逐字一致的终态：`event: retry`（若可重试）+
  `turn_completed{status: failed, recovery: "retry"}`。

观测（见 `docs/design/observability.md`）：

| 出口 | 内容 |
|---|---|
| SSE `event: model_fallback` | `from_model` / `to_model` / `from_is_primary` / `error` / `attempts_on_from` / `to_provider` |
| `Usage.model` | 本回合**实际服务**的模型 key（降级后是最后接住的那个） |
| `Usage.fallbacks` | 本回合降级次数 |
| `model_fallbacks_total{from,to}` | 指标口径（label 都是 catalog key） |
| `GET /threads/{id}/usage` | `used_model` + `fallbacks`（跨回合累加） |

### 模型角色（issue #244）

`default` 之外，清单可以有四个角色 / 部署级降级链：

| 字段 | 用途 | 为空时的回退 |
|---|---|---|
| `background` | 标题 / 摘要 / 记忆等后台任务 | `default` |
| `compaction` | 上下文压缩 | `default`（会话自己的模型） |
| `fetch` | 抓取 / 检索类后台任务 | `background` |
| `fallback` | 所有模型共享的降级候选 | 无（只用条目自己的 `fallbacks`） |

规则与 `default` / 条目级 `fallbacks` 相同：引用必须是**存在且可见**的 key，
否则 `load_strict()` **启动失败**；`fallback` 内重复也启动失败。运行期
`resolve_role_chain(role)` 先按上表展开角色 key，再拼出
`[角色模型] + 角色模型.fallbacks + 清单.fallback`，按 key 去重、跳过主模型。
`base_url` 非空时必须是 `http(s)://host…`；空 = provider 未配置（WARN，
运行期仍是 `/keys/test` 的 `provider_unconfigured` / 解析时的 `key_missing`）。
非 `local` / 非 replay 的 provider 必须有非空 `api_key_env`，但**不要求密钥已设置**。

---

## 3. `GET /api/v1/models`（P0.4：前端形状 + 诚实子集）

dsalpha 的 `ModelsResponse`（`apps/web/src/api/model.ts`）很大；这里只实现
**选择器与模型接入页真正读的字段**，其余诚实返回空值或由部署清单生成：

```jsonc
{
  // 按 provider 分组 —— useAllModels/ModelSelector 按这个渲染 <optgroup>
  "models": {
    "deepseek": { "models": ["deepseek-v4.1-flash"] }
  },
  // 访问过滤按 metadata.provider 分组；缺了它选择器一个模型都不显示
  "model_metadata": {
    "deepseek-v4.1-flash": {
      "provider": "deepseek",
      "display_name": "DeepSeek V4.1 Flash",
      "tier": 0,
      "context_window": 128000,
      "available": true,          // 多给的诚实事实（不在前端类型里）
      "locked": false,            // 同上
      "reasoning_efforts": ["low", "high"]  // 空数组/缺省 = 没有推理档位
    }
  },
  // 空目录时 {}；角色已按回退规则展开（issue #244）。
  "system_defaults": {
    "default_model": "deepseek-v4.1-flash",
    "background_model": "deepseek-chat",
    "compaction_model": "deepseek-v4.1-flash",
    "fetch_model": "deepseek-chat",
    "fallback_models": ["deepseek-reasoner"]
  },
  // 本部署没有这些概念：空对象/空数组，不编造
  "compaction_profiles": {},
  "search_providers": {},
  // provider 目录：由清单的 providers 段生成，与用户/套餐无关
  "provider_catalog": [
    {
      "provider": "deepseek",
      "display_name": "DeepSeek",
      "access_type": "api_key",       // api_key | coding_plan | oauth | local
      "brand_key": "deepseek",
      "byok_eligible": true,
      "region": "intl",               // 有就填
      "sdk": "openai",                // 缺省按 kind
      "base_url": "https://api.deepseek.com/v1"   // = 清单的 client_base_url；服务端 base_url 不外发
    },
    {
      "provider": "local",
      "display_name": "Local",
      "access_type": "local",
      "brand_key": "local",
      "byok_eligible": false,
      "sdk": "openai"
    }
  ],
  // 可 BYOK 的 provider 去哪里找用户保存的 key：精确 slug，无跨 slug 共享
  "key_candidates": {
    "deepseek": { "slugs": ["deepseek"], "shared": ["deepseek"] }
  },

  // 旧形状（加字段保留，向后兼容）：扁平数组 + plan_tier + default
  "catalog": [
    {
      "key": "deepseek-v4.1-flash",
      "display_name": "DeepSeek V4.1 Flash",
      "provider": "deepseek",
      "tier": 0,
      "context_window": 128000,
      "reasoning_efforts": [],
      "available": true,
      "locked": false
    }
  ],
  "plan_tier": 1,
  "default": "deepseek-v4.1-flash"
}
```

**规则**：

| 情况 | 返回 |
|---|---|
| `visible: false` | 不返回 |
| `tier > plan_tier` | 返回，`locked: true`（灰显，可点击升级；**不隐藏**） |
| 平台 key 未配置（`api_key_env` 未设） | 返回，`available: false` |
| `provider_catalog` | 清单里每个 provider 一条；没配置的接入方式（如本部署的 `coding_plan`）不出现 |
| `key_candidates` | 可 BYOK 的 provider 精确 slug；`local` / `oauth` / `byok_eligible: false` 不列 |
| 用户的 BYOK key | 运行时消费尚未接（见 §6 未决 1），所以 `available` **不因用户 key 变化**；接入页的连接状态由 `/users/me/api-keys` 表达 |

**未实现（P2/P3 再补，现在返回空值）**：

| 字段 | 为什么不填 |
|---|---|
| `compaction_profiles` | 没有前端那套 compaction preset 目录 |
| `search_providers` | 没有 web-search provider 目录 |
| `gateway_index` | 没有网关目录 |

形状契约在 `contract/fixtures/models.json`（手写自前端 TS，`apps/server/tests/shape_contract.rs` 校验）。

为什么"不隐藏而是灰显"：隐藏会让用户以为产品没有这个能力；灰显能解释为什么。

---

## 4. 线程选择与校验

- `POST /v1/threads` 与 `POST /v1/threads/{id}/turns` 都可带 `model`；省略则用 `default`；
- 校验顺序：**存在 → visible → tier 达标 → provider key 已配置**；
  任一失败返回 **400 `detail.code = "model_unavailable"`** 并在 detail 里说明原因；
- 选中后写进 `ThreadSettings.model`（已有字段），**之后不可改**（换模型 = 新线程，
  与"runtime 不可改"同理：模型不同，上下文语义不同）；
- 回合执行时按 `ThreadSettings.model` 从目录里取 provider 配置，构造 `dyn Model`；
  构造失败 → `500 model_init_failed`，并把该模型标记为 `available: false`（下一次列表可见）。

---

## 5. 与 `roostbot-providers` 的接法

```text
ModelCatalog (启动时加载 models.json；坏清单 = 启动失败)
   └─ resolve_chain(key) -> ResolvedChain { primary, fallbacks[] }   // issue #187
        └─ 每条 ResolvedModel 按 provider.kind 分派：
             openai_compat     → OpenAiCompatConfig::new(..) → build_model()
             anthropic_compat  → AnthropicCompatConfig::new(..) → build_anthropic_model()
                  └─ Arc<dyn Model>（主模型 + 候选，各自包一层流式指标装饰器）
```

**key 的缓存**：`Arc<dyn Model>` 按 `model.key` 缓存进 `AppState`；provider 配置变更 →
进程重启（v1 不做热重载，简单优先）。

**密钥缺失时的行为**：不要启动失败，也不要静默用假模型。`GET /v1/models` 标
`available: false`，发消息时若选中它 → 400 并明确说"平台未配置该模型的密钥"。
（测试环境用 `EchoModel` 兜底，仅当 `ROOSTBOT_ALLOW_SCRIPTED_MODEL=1`。）

---

## 6. 未决

1. **BYOK**（用户自带 key）：批次 2 已落 `user_api_keys` 表与 `/users/me/api-keys` 接口；
   issue #241 起 `provider_catalog` / `key_candidates` 已能表达"这个 provider 可加 key、
   key 存在哪个 slug 下"。但让**模型解析真正读取用户 key** 仍未完成（还依赖 KMS 与
   `/users/me/api-keys` 的形状对齐）；在那之前 `available` 只按部署 env key 计算，
   不伪造用户 key 的可用性。
2. **套餐来源**：批次 2 起从 `users.plan_tier` 读（0 = 免费，>0 需订阅）；
   订阅写入（webhook / 计费）还没有，先由运维 / 测试直接改表。
3. **热重载清单**：改 JSON 要重启；若运维需要 SIGHUP 热加载，另开任务。
4. **每模型定价**：`providers.json` 在 dsalpha 里带 pricing（input/output/cache 分档），
   我们的计费还没做，等计费落地再补。
