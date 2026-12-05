<h1 align="center">roostbot</h1>

<h3 align="center">A local-first desk of financial research agents, written in Rust.</h3>

<p align="center">
  One agent loop, items as the source of truth, and every surface of the
  <a href="https://github.com/roost-infra/dsalpha">dsalpha</a> web app talking to a Rust backend.
</p>

<p align="center">
  <a href="#why-roostbot"><strong>Why roostbot</strong></a> ·
  <a href="#feature-highlights"><strong>Features</strong></a> ·
  <a href="#harness-design"><strong>Harness design</strong></a> ·
  <a href="#architecture"><strong>Architecture</strong></a> ·
  <a href="#security"><strong>Security</strong></a> ·
  <a href="#get-started"><strong>Get started</strong></a> ·
  <a href="#status"><strong>Status</strong></a>
  <br />
  English · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/license-Apache%202.0-green?style=flat-square" alt="License: Apache 2.0" />
  <img src="https://img.shields.io/badge/rust-1.92+-orange?style=flat-square&logo=rust" alt="Rust 1.92+" />
  <img src="https://img.shields.io/badge/edition-2024-555?style=flat-square" alt="Rust edition 2024" />
  <img src="https://img.shields.io/badge/node-22-blue?style=flat-square&logo=nodedotjs" alt="Node 22" />
  <img src="https://img.shields.io/badge/status-beta-yellow?style=flat-square" alt="Status: beta" />
</p>

<p align="center">
  <img src="assets/readme/market-view.png" alt="The market center: a GOOGL chart with candles, moving averages, volume and RSI, next to a chat panel where the agent answers questions about the same chart" width="900" />
  <br />
  <sub>The market center is served by the Rust backend: multi-source quotes, candles, depth and details, with the agent in the panel beside it</sub>
</p>

## Why roostbot

dsalpha proved the harness: a workspace, tools, memory and a loop that keeps a
thesis alive for weeks. roostbot rewrites the backend in Rust without changing
the idea, or the front end that talks to it.

Three convictions shape it:

- **Items are the truth.** Every turn is a stream of items — user message,
  reasoning, tool call, tool result, artifact — and the transcript is a
  projection of them, not a second log kept alongside. Reload, replay and
  resume all read the same rows. ([ADR 0013](docs/adr/0013-items-as-history.md))
- **One loop, every surface.** Chat, the market panel, rooms, automations and
  subagents all enter the same single agent loop; there is no second engine.
  ([ADR 0010](docs/adr/0010-single-harness.md))
- **Autonomy needs a boundary you set.** Only actions that are irreversible or
  expensive ask for approval, and asking *ends the turn* instead of parking a
  thread in a hidden wait. Approve, and the run resumes where it stopped.

## Feature highlights

### 💬 Chat that survives reloads and resume

Threads are gapless event streams (`run:<uuid>#<seq>`), so a dropped SSE
connection resumes from its cursor, and a stopped turn can be inspected item by
item. The same rows feed the model context, the sidebar and the replay API.

### 📊 Market data without an API key

Quotes, intraday bars, daily bars, search, depth, tick details and A-share fund
flow come from a **multi-source chain** — Eastmoney → Tencent → Sina, each with
its own circuit breaker. One source rate-limits us and the panel keeps drawing;
the response names the source it actually used.

<p align="center">
  <img src="assets/readme/dashboard.png" alt="The dashboard: market overview, watchlist and portfolio widgets beside a chat composer" width="820" />
</p>

### 🖊️ Charts the agent can draw on

`draw_chart_annotation` / `manage_chart_annotations` write levels, trendlines,
zones, markers, fib retracements and dated events into the chart the user is
looking at. The write is persisted first, then streamed as an artifact event, so
a failed write never leaves a ghost line.

### ✅ Approvals end the turn, they do not block it

Being asked is an interrupt: the turn reaches a real `interrupted` state, the
pending approval becomes an item, and answering it starts a resume turn that
executes the call with the arguments the model proposed. `approve_always` writes
a thread rule; user-level standing approvals live in preferences and are read
when the call is proposed, not when it runs.

<p align="center">
  <img src="assets/readme/approval-before.png" alt="An approval card above the composer: the tool, its arguments and approve / always allow / deny buttons" width="48%" />
  <img src="assets/readme/approval-after.png" alt="The same thread after approving: the card is settled and the tool result appears in the transcript" width="48%" />
</p>

### 🧰 Tools, gated by capability

29 tools ship in-tree: files, shell, code execution, subagents, market data,
knowledge notes, rooms, bots and delegation, plans, artifacts and chart
annotations. A tool whose capability is not configured is **not registered** —
the model never sees a button that can only answer 503.

### 🗂️ Workspaces, knowledge, rooms and artifacts

Workspaces own a sandbox folder; knowledge notes, rooms and artifacts live
beside them. Write paths go through the same service layer as the HTTP API, so
the UI and the agent cannot disagree about what a file is.

### 🤖 Subagents that are real threads

Delegation spawns a child thread with its own identity, not a hidden call: it
shows up in the sidebar, can be steered, and its result comes back as an item.

### 🧪 Sandboxes, honestly optional

`docker`, `daytona` and `local` are the same trait with different guarantees.
A provider that cannot do desktop or browser says so (`501 desktop_unavailable`)
instead of showing a black rectangle. Desktop takeover (view / control /
screenshots) is wired to Daytona's `computer_use`; browser automation runs
Playwright MCP inside the sandbox.

## Harness design

**What reaches the model, in what shape, and what it may act on.**

### Single loop

One engine (`roostbot-agent`) runs every turn: preflight → model request →
tool calls → results → next step. Middleware hooks cover the cross-cutting
concerns (approval gate, plan tracking, cancellation) instead of a second
orchestration layer.

### Items as truth

`roostbot-protocol` defines the item kinds and a per-thread gapless `seq`. A
turn is a range of items; the model context is a projection of them with a strict
prefix discipline (one session-system item first, ephemeral content only at the
tail) so the provider's prefix cache stays warm across steps.

### Context and the prefix cache

The stable prefix is hashed and reported (`PrefixDiag`), and anything ephemeral
— a skill body, a screenshot, a just-produced tool result — is appended after
it. That is why a resumed turn and a reloaded thread produce the same request.

### Tools

Tools are thin: schema, ownership check, call into an existing service, error
translation. Nothing re-implements HTTP logic. Dangerous families are declared
once (`ActionKind`) and the approval gate decides whether they ask.

### Skills

Skills are `SKILL.md` files: 8 are bundled (`assets/skills`) and adapted to the
tools that actually exist here; workspace and user skills can shadow them. A
message may name up to three skills, injected as an ephemeral tail — never in the
stable prefix.

### Models

Any OpenAI-compatible endpoint. Development uses DeepSeek via
`ROOSTBOT_MODELS_PATH` + `ROOSTBOT_DEEPSEEK_API_KEY`; the demo accepts
`deepseek-chat` and `deepseek-reasoner`.

### Deterministic replay

Three canonical turns — a plain reply, a tool call, and an approval interrupt —
are recorded at the `Model` trait boundary in `contract/transcripts/*.json`
(request, streamed pieces, response, usage). CI replays them offline, with no
API key:

```bash
just replay
# = cargo test -p roostbot-providers --test transcript_replay
```

A missing transcript or a changed prompt/tool/sampling parameter fails the test;
replay never falls back to the network. `ROOSTBOT_MODEL_MODE=replay` makes the
model factory read transcripts instead of building a provider client;
`ROOSTBOT_TRANSCRIPT_DIR` overrides the directory (default
`contract/transcripts`). To record a live flow, start the server in record mode
and pick a transcript name:

```bash
ROOSTBOT_MODEL_MODE=record \
ROOSTBOT_TRANSCRIPT=my-flow \
cargo run -p roostbot-server
```

Every model call appends to `contract/transcripts/my-flow.json`. Commit the
file, then replay it with
`ROOSTBOT_MODEL_MODE=replay ROOSTBOT_TRANSCRIPT=my-flow`. The three committed
engine-behaviour fixtures can be regenerated without any network access:

```bash
just record-transcripts
# = cargo test -p roostbot-providers --test transcript_replay \
#     regenerate_transcripts -- --ignored
```

See `docs/adr/0028-transcript-replay.md`.

## Architecture

```
apps/server ──► roostbot-api ──► roostbot-agent (loop)
                                 ├─ roostbot-tools   (29 tools)
                                 ├─ roostbot-market  (multi-source quotes)
                                 ├─ roostbot-sandbox (docker/daytona/local)
                                 └─ roostbot-providers (OpenAI-compatible)
               ├─ roostbot-store  (Postgres or in-memory)
               ├─ roostbot-wire   (items ⇄ SSE frames)
               └─ roostbot-frame  (memory / Redis / NATS fan-out)
apps/worker ──► automations, price monitor, wakeups
apps/web    ──► the dsalpha web app (unchanged protocol)
```

| Crate | What it owns |
| --- | --- |
| `roostbot-core` | ids, settings, shared types |
| `roostbot-protocol` | item kinds, thread/turn model, events |
| `roostbot-agent` | the loop, middleware, approval gate |
| `roostbot-tools` | fs, exec, market, knowledge, rooms, bots, chart, plan |
| `roostbot-market` | source chain, cache, fixtures |
| `roostbot-sandbox` | docker, daytona, local providers |
| `roostbot-store` / `roostbot-db` | repositories and migrations (Postgres) |
| `roostbot-api` | routes, SSE, desktop, browser, MCP |
| `roostbot-wire` / `frame-*` | frame encoding and fan-out |

## Security

- **Approvals:** only guarded actions ask (`publish_artifact` by default;
  `run_command` / `execute_code` too when execution is local rather than
  sandboxed). Answering is authenticated and scoped to the approval's owner.
- **Sandbox:** `unsafe_code = "forbid"`, `panic = "abort"` in release. A
  sandboxed container is started with an explicit CPU/memory cap, workspace
  mounts and a scrubbed environment (`crates/roostbot-sandbox/src/docker.rs`,
  `create_args`). It is **not** yet hardened: there is no `--network none`,
  mounts are read-write, and `--cap-drop`, `--pids-limit`,
  `--security-opt no-new-privileges` and a read-only rootfs are not passed. Use
  the sandbox as a convenience boundary, not as a hostile-code boundary.
- **Secrets:** provider keys and MCP OAuth tokens are encrypted at rest; the API
  never returns plaintext and tests assert it.
- **Honesty:** unconfigured capabilities answer a stable code
  (`market_unconfigured`, `desktop_unavailable`, `browser_unavailable`) rather
  than an empty success, and 404 never reveals whether a resource exists.

## Get started

**Full stack in containers (Postgres + Redis + server + worker + web):**

```bash
cp .env.example .env        # 填入 ROOSTBOT_DEEPSEEK_API_KEY
docker compose up -d --wait # 首次构建 Rust 镜像约 5–10 分钟
# web: http://127.0.0.1:8080   api: http://127.0.0.1:8000
docker compose logs -f server
docker compose down         # 加 -v 连数据卷一起删
```

`deploy/` 下是三个镜像配方：后端（Rust release）、前端（pnpm build + nginx）、
以及 nginx 的 SSE/WS 反代配置。工作区数据挂 `roostbot-data` 卷，模型清单挂
`deploy/models.json`（换模型只改这一个文件）。

**Or run it on your host** (Rust 1.92+, Node 22+, pnpm 12+; Postgres optional —
the demo runs on an in-memory store):

```bash
git clone https://github.com/roost-infra/roostbot.git
cd roostbot
cp .env.example .env

# backend (http://127.0.0.1:8000)
cargo run -p roostbot-server

# web (http://127.0.0.1:5173, proxies to the backend)
pnpm --dir apps/web install
pnpm --dir apps/web dev
```

A minimal development profile looks like this:

```bash
ROOSTBOT_DEV_NO_AUTH=1                    # single local user, no sign-in
ROOSTBOT_SANDBOX_PROVIDER=local           # docker | daytona | local | none
ROOSTBOT_ALLOW_LOCAL_EXEC=1               # let run_command/execute_code touch the host
ROOSTBOT_MODELS_PATH=/tmp/models.json     # OpenAI-compatible catalog
ROOSTBOT_DEEPSEEK_API_KEY=sk-...          # provider key
ROOSTBOT_MARKET_SOURCES=eastmoney,tencent,sina   # source chain order
```

Optional keys and what they unlock:

| Setting | Unlocks |
| --- | --- |
| `DATABASE_URL` | Durable threads, approvals, workspaces, desktop sessions |
| `ROOSTBOT_SANDBOX_PROVIDER=docker` | Container execution (needs a working Docker daemon) |
| `ROOSTBOT_SANDBOX_PROVIDER=daytona` + `DAYTONA_API_KEY` | Cloud sandboxes and desktop takeover |
| `ROOSTBOT_ASTOCK_MCP_URL` | Deep A-share data via [astock-data-mcp](docs/integrations/astock-data-mcp.md) (8 tools exposed) |
| `ROOSTBOT_BROWSER_MCP_URL` | Playwright MCP endpoint for sandbox browsers |
| `ROOSTBOT_FRAMES=redis` + `ROOSTBOT_FRAMES_URL` | Multi-instance SSE fan-out |
| `ROOSTBOT_PUBLIC_BASE_URL` | PTC control-plane RPC from remote sandboxes (`/api/v1/ptc/call`; see [ptc.md](docs/contracts/ptc.md) §7) |

Verification worth running after a change:

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo test -p <affected-crate>
cargo run -q -p roostbot-server -- --dump-routes > /tmp/routes.json \
  && diff -u contract/implemented-routes.json /tmp/routes.json
```

## Status

**Beta.** The front end, the loop, tools, approvals, market data, desktop
takeover and skills work end to end; some surfaces are intentionally partial.

| Area | State |
| --- | --- |
| HTTP/SSE contract (dsalpha web) | 304 / 342 routes; gaps are deliberate non-goals or need infra (backups) |
| Tools | 29 registered, capability-gated |
| Approvals | terminal interrupt + resume, batch cards, standing approvals |
| Market data | multi-source quotes/bars/depth/details/fund-flow; keyless |
| Desktop | Daytona `computer_use`: sessions, takeover, screenshots (WS next) |
| Browser | docs + egress policy + Playwright MCP wiring; routes in progress |
| Skills | 8 of dsalpha's 44 migrated and adapted |
| Automations | cron / once / price triggers, delivery to threads |
| Real-time push | poll-based today; Redis-backed streaming is next |
| Non-goals | brokerage orders, Claude Code, insights, vault reveal |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Branches are `feat/`, `fix/`, `docs/`,
`chore/` or `refactor/`; PRs squash-merge after CI (`rust`, `contract`, `deny`,
`web`; `pg` when the runner allows containers).

## License

Apache 2.0. See [LICENSE](LICENSE).
