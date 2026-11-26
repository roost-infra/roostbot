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
    }
  ],
  "providers": {
    "deepseek": {
      "base_url": "https://api.deepseek.com/v1",
      "api_key_env": "ROOSTBOT_DEEPSEEK_API_KEY"   // 密钥只从环境变量读，不进清单
    },
    "anthropic": {
      "base_url": "https://api.anthropic.com/v1",
      "api_key_env": "ROOSTBOT_ANTHROPIC_API_KEY"
    }
  }
}
```

### 部署前必须核对的三件事

1. **只支持 OpenAI 兼容协议**：`roostbot-providers` 目前只有一个适配器。清单里放
   Anthropic / Gemini 原生协议会**看起来能用、实际调不通**——加 provider 必须先加适配器。
   （所以 v1 清单里只有 `echo` 与 `deepseek`。）
2. **`base_url` 与 `model_id` 是部署事实**，不同部署的网关不同；默认值只是示例。
   改动只动 `models.json`，不动代码。
3. **`context_window` 影响压缩时机**：填小了会过早压缩（安全），填大了会等到撞墙才压（危险）。

三条硬约束（dsalpha 的教训）：

1. **密钥永不进清单**，清单里只放 `api_key_env` 变量名；
2. **`key` 是稳定标识**，改厂商模型名不动 `key`（否则老线程的历史选择会失效）；
3. **`visible: false` 保留在清单里**（灰度、下线中），只是不返回给前端。

---

## 3. `GET /v1/models`

```jsonc
{
  "models": [
    {
      "key": "deepseek-v4.1-flash",
      "display_name": "DeepSeek V4.1 Flash",
      "provider": "deepseek",
      "tier": 0,
      "context_window": 128000,
      "reasoning_efforts": [],
      "available": true,          // false = 平台 key 未配置（诚实告诉前端，而不是隐藏）
      "locked": false             // true = 套餐不够，前端灰显并提示升级
    }
  ],
  "plan_tier": 1,                 // 当前用户的套餐等级
  "default": "deepseek-v4.1-flash"
}
```

**规则**：

| 情况 | 返回 |
|---|---|
| `visible: false` | 不返回 |
| `tier > plan_tier` | 返回，`locked: true`（灰显，可点击升级；**不隐藏**） |
| 平台 key 未配置（`api_key_env` 未设） | 返回，`available: false` |
| 用户的 BYOK 模型 | v1 不做；将来 `locked: false` 且 `available: true` |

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
ModelCatalog (启动时加载 models.json)
   └─ resolve(key) -> ProviderSpec { base_url, api_key(从 env 读), model_id, extra }
        └─ roostbot_providers::OpenAiCompatConfig::new(...) → build_model()
             └─ Arc<dyn Model>  （按 key 缓存，避免每回合重建 client）
```

**key 的缓存**：`Arc<dyn Model>` 按 `model.key` 缓存进 `AppState`；provider 配置变更 →
进程重启（v1 不做热重载，简单优先）。

**密钥缺失时的行为**：不要启动失败，也不要静默用假模型。`GET /v1/models` 标
`available: false`，发消息时若选中它 → 400 并明确说"平台未配置该模型的密钥"。
（测试环境用 `EchoModel` 兜底，仅当 `ROOSTBOT_ALLOW_SCRIPTED_MODEL=1`。）

---

## 6. 未决

1. **BYOK**（用户自带 key）：批次 2 已落 `user_api_keys` 表与 `/users/me/api-keys` 接口，
   但 v1 的 `SecretBox` 是 `v0:` base64 占位（**不是加密**）；接 KMS 并让模型解析真正读取用户 key 之后才算完成。
2. **套餐来源**：批次 2 起从 `users.plan_tier` 读（0 = 免费，>0 需订阅）；
   订阅写入（webhook / 计费）还没有，先由运维 / 测试直接改表。
3. **热重载清单**：改 JSON 要重启；若运维需要 SIGHUP 热加载，另开任务。
4. **每模型定价**：`providers.json` 在 dsalpha 里带 pricing（input/output/cache 分档），
   我们的计费还没做，等计费落地再补。
