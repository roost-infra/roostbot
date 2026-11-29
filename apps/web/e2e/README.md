# Functional e2e

`pnpm test:e2e` runs the functional smoke specs in `e2e/functional/` against the
real Vite dev server. Every `/api/v1/*` call is intercepted by the spec, so the
suite needs **no Rust server, database, or provider key**.

```bash
pnpm test:e2e        # headless
pnpm test:e2e:ui     # interactive
```

The smoke boots the app in OSS mode (the `AuthContext` local-dev identity, since
this deployment has no login screen), opens a thread, sends a message, and
asserts the streamed reply renders in the transcript.

Add a spec under `e2e/functional/` for another user-visible path. The
benchmarks in `e2e/perf/` are a separate opt-in suite (`PERF=1`); see
[`perf/README.md`](./perf/README.md).
