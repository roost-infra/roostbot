---
name: run-workflow
description: "Fan a data-driven pipeline out across subagents with the native workflow engine (list/create/update/delete/run_workflow). Use for one dispatch per ticker, filing or finding, then synthesize. Triggers on fan out, parallel subagents, workflow pipeline, ticker briefs."
---

# Programmatic Workflows

This deployment has the native **RunWorkflow** engine. It is declarative JSON,
not JavaScript: no eval, no QuickJS. The five tools are available:

```
list_workflows   列出内置 + 当前用户保存的 workflow
create_workflow  保存一份 JSON DAG，不执行
update_workflow  更新定义（expected_version 防并发覆盖）
delete_workflow  删除用户定义（同名内置重新可见）
run_workflow     创建后台 run 并立即返回；进度走 workflow 帧，结果用 run_id 查
```

Built-ins ship in `assets/workflows/`:

- `ticker-briefs` — one research child per ticker, then synthesize.
- `filing-risk-sweep` — read each filing, then stress-test that summary; per
  ticker stages run independently with no barrier between stages.

List them first: `list_workflows()`.

## Definition shape

```json
{
  "name": "ticker-briefs",
  "version": 1,
  "description": "对每个标的并行研究，再汇总",
  "params_schema": {
    "type": "object",
    "required": ["tickers"],
    "properties": {
      "tickers": { "type": "array", "minItems": 1, "items": { "type": "string" } }
    }
  },
  "fail_fast": true,
  "max_concurrency": 4,
  "steps": [
    {
      "id": "research",
      "type": "map",
      "over": "params.tickers",
      "max_concurrency": 4,
      "step": {
        "type": "agent",
        "subagent": "research",
        "prompt": "研究 {{item}} 的行情与新闻，输出 JSON",
        "output": "json",
        "required": true,
        "schema": { "type": "object", "required": ["summary"] }
      }
    },
    {
      "id": "synthesize",
      "type": "agent",
      "subagent": "general-purpose",
      "prompt": "根据以下结果写简报：{{steps.research}}",
      "depends_on": ["research"]
    }
  ]
}
```

Step types:

| type | 语义 |
|---|---|
| `agent` | 派一个子代理；`subagent` 是角色名，`output` 可 `text` / `json`，`schema` 可选 |
| `map` | 对数组每项跑同一个子步骤，保留输入顺序；`over` 如 `params.tickers` |
| `pipeline` | 对每项依次跑多个 stage，项与项之间无屏障；stage 用 `{{prev}}` 取上一段输出 |
| `parallel` | 显式并发多个子步骤 |
| `pass` | 常量 / 参数映射占位 |

Templates only do lookup, no expressions:

```
{{params.x}}  {{steps.id}}  {{item}}  {{index}}  {{prev}}
```

`required: true` 的 agent 失败会让整次 run 失败；非 required 的项默认置
`null`。`fail_fast: true` 时第一个失败立即终止。

## Pipeline (no barrier)

`filing-risk-sweep` is the canonical example:

```json
{
  "id": "reviewed",
  "type": "pipeline",
  "over": "params.tickers",
  "max_concurrency": 4,
  "stages": [
    { "type": "agent", "subagent": "research",
      "prompt": "读 {{item}} 的最新财报，输出摘要" },
    { "type": "agent", "subagent": "equity-analyst",
      "prompt": "压力测试 {{item}} 的摘要：{{prev}}" }
  ]
}
```

Each ticker walks stage 1 → stage 2 independently. A slow filing does not hold
up the others.

## Running

```
run_workflow(workflow="ticker-briefs", params={"tickers": ["NVDA", "AMD"]})
```

Returns a run id immediately. Do not wait for it inside this turn; the workflow
runs in the background and its progress arrives as workflow frames. Read the
result later by run id.

## Save and reuse

Use `create_workflow` for a new JSON DAG, `update_workflow` to change one
(expected_version), `delete_workflow` to remove a user definition. Built-ins
cannot be deleted; saving a same-named definition shadows the built-in.

Keep run prompts explicit about output shape. For JSON steps the engine already
appends the JSON-only instruction and retries once on parse/schema failure.
