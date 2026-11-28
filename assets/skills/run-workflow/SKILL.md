---
name: run-workflow
description: "Fan a data-driven pipeline out across subagents and synthesize the results, using spawn_agent / wait_agent by hand; there is no RunWorkflow tool in this deployment. Triggers on fan out, parallel subagents, one per ticker, workflow pipeline."
---

# Programmatic Workflows (fan-out by hand)

## Availability in this deployment

**No workflow runner.** This deployment has no `RunWorkflow` tool, no JavaScript
pipeline executor, no `.agents/workflows/` store and no `TaskOutput`. The orchestration
still happens — by hand, with `spawn_agent` (one child per item, the prompt carries
everything the child needs), `wait_agent` to collect, `send_message` to steer and
`close_agent` when a child is done. Fan out a handful at a time rather than 64: the
limit is your own step budget, and you collect the results in the conversation rather
than from a `result.json`. The sections below explain the pipeline semantics (fan-out,
no barrier between stages, null-on-failure, synthesis over raw output) so you can hold
the same shape by hand; the JavaScript API is reference, not runnable, and no script
file below will execute.

**Files this deployment does not ship.** This asset is the `SKILL.md` only. Where the
text below points at a `references/`, `scripts/`, `assets/` or `TROUBLESHOOTING.md`
file from the original skill pack, treat it as background you must reconstruct from
the rules stated here — not as a file you can open. If the user's workspace holds a
copy of the pack, read it there and say that is where it came from.


Use a fan-out when a deterministic pipeline should orchestrate multiple subagents —
fan-out research then synthesize, classify then act per item, generate then verify.
Prefer it over spawning one subagent at a time when the dispatches are data-driven (one
per ticker, per filing, per finding). Do NOT fan out for a single subagent (spawn one
and wait) or for code that dispatches nothing (use `execute_code`).

## How this runs here

There is no workflow runner in this deployment (see Availability). The same pipeline
runs by hand:

1. `spawn_agent` one child per item. The prompt carries everything — the child sees
   nothing of this conversation, of the script, or of its siblings.
2. `wait_agent` to collect, or `send_message` to steer a child that is still working.
3. Synthesize in your own reply from the children's final texts. There is no
   `result.json` and no child-output tool; a child that returns nothing usable is a gap
   you name, not a zero.
4. `close_agent` when a child is done.

Keep the fan-out to a handful at a time: each child is a real turn, so the limit is
your own step budget rather than a dispatch cap.

## The script (reference — nothing here executes)

The upstream tool ran a JavaScript script server-side. Nothing runs one here, so treat
this as the shape a hand-run pipeline takes in pseudocode.

You write JavaScript (ES2020). It executes server-side: the script itself cannot touch the workspace filesystem — the subagents it dispatches can. The script must declare a pure object literal first:

```js
export const meta = { name: 'ticker-briefs', description: 'Fan out research, synthesize' }
```

`name` (letters, digits, `-`, `_`) and `description` are required; no variables or function calls inside the literal. The rest of the body is free-form async JS — top-level `await` and `return` both work, and the `return` value (JSON-serializable) becomes the run result. Return a synthesis rather than the raw children: a large result is clipped for display, and a clipped object is unparseable.

## Built-ins (reference semantics)

- `await agent(prompt, opts?)` — dispatch one subagent, resolve to its result text. The child starts blank: it sees nothing of this conversation, of the script, or of its sibling children, so the prompt must carry everything it needs — and its final text is the whole of what comes back. `opts`: `agentType` (default `'general-purpose'`; same types as `spawn_agent`), `label` (display name), `phase` (progress group), `schema` (JSON Schema — the child answers as matching JSON and the resolved value is the **parsed object**, or `null` if it cannot).
- `await pipeline(items, ...stages)` — **the default for multi-stage work.** Each item flows through every stage independently, with NO barrier between stages: item A can be in stage 3 while item B is still in stage 1, so the run costs the slowest single chain rather than the sum of each stage's slowest item. Each stage receives `(prevResult, originalItem, index)`; a throwing stage nulls that item and skips its remaining stages.
- `await parallel(thunks)` — run an array of `() => Promise` thunks concurrently, resolving to results in order; already-started promises (`parallel([agent(...), ...])`) work too. Use it for a single fan-out, or where the next step genuinely needs the whole set at once — dedup across all results, an early exit when the count is zero, one child weighing the others. Needing to `map`/`filter` between stages is not such a case: do that inside a pipeline stage.
- `phase(title)` / `log(message)` — progress markers streamed live to the user.
- `args` — the `params` value the run was given, verbatim.

Failure semantics:

- A failed slot resolves to **`null`** — the child errored, timed out, or the run had already spent its dispatch cap. Read `null` as "no result from this call", never as "the child ran and found nothing": a run whose children all return `null` has produced nothing, so check before reporting success and write the synthesis to survive partial results.
- A call your script got wrong — unknown `agentType`, an oversized prompt or schema — is a bug rather than a failure, and so is an ordinary typo or a wrong shape handed to a helper. Those end the run with the real error, in a `parallel` slot or a `pipeline` stage too, instead of leaving you a silent list of nulls to explain.

Limits (defaults): 64 dispatches per run, 8 running at once — extra `agent()` calls queue, so fan out freely — and 30 minutes per child.

## Examples

Single fan-out — one dispatch per item, synthesized in JS:

```js
export const meta = { name: 'ticker-briefs', description: 'Research each ticker, then synthesize' }

phase('Research')
const briefSchema = {
  type: 'object',
  properties: { summary: { type: 'string' }, risks: { type: 'array', items: { type: 'string' } } },
  required: ['summary'],
}
const results = await parallel(args.tickers.map((t) => () =>
  agent(`Research ${t}: fundamentals, recent news, key risks.`, { agentType: 'research', label: t, schema: briefSchema })))

phase('Synthesize')
const briefs = {}
const failed = []
results.forEach((r, i) => { if (r !== null) briefs[args.tickers[i]] = r; else failed.push(args.tickers[i]) })
log(`${Object.keys(briefs).length} briefs, ${failed.length} failed`)
return { briefs, failed }
```

Two stages per item, no barrier — a slow filing never holds up the others:

```js
export const meta = { name: 'filing-risk-sweep', description: 'Summarize each filing, then stress-test it' }

const reviewed = await pipeline(
  args.tickers,
  (ticker) => agent(`Summarize ${ticker}'s latest 10-Q: segment results, guidance changes, new risk language.`,
    { agentType: 'research', label: ticker, phase: 'Read' }),
  (summary, ticker) => summary === null ? null : agent(
    `Challenge this ${ticker} summary — what does it overstate, omit, or take on trust?\n\n${summary}`,
    { agentType: 'equity-analyst', label: `${ticker} review`, phase: 'Challenge' }),
)

log(`${reviewed.filter((r) => r !== null).length}/${args.tickers.length} reviewed`)
return Object.fromEntries(args.tickers.map((t, i) => [t, reviewed[i]]))
```

Set `phase` per dispatch rather than calling `phase()` inside a stage: items run concurrently, so a global marker set mid-pipeline reflects whichever item reached it last. Guard each stage on its input, and test against `null` rather than truthiness — `0`, `false` and `""` are answers a child succeeded with, and `summary && agent(...)` would drop them as failures.

## Saved recipes

There is no workflow store and no runner. To keep a recipe you expect to run
again, write it as a markdown file in the workspace (`write_file`) with the item list,
the per-item prompt template, the collection rule and the synthesis outline; re-read it
(`read_file`) next time and execute the same steps by hand.

## Running

The runner does not exist here, so there is no task id and no background run. The
manual loop is: spawn the children, wait on them, read the results in the conversation,
and close them. A child's result arrives as a message, not as a file under
`.agents/threads/.../workflows/`.

Failure semantics to keep by hand: a child that errors or times out yields nothing —
read it as "no result", never as "the child ran and found nothing". Check before
reporting success, and write the synthesis so it survives partial results.
