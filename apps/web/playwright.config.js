// @ts-check
/**
 * Playwright configuration for the web app.
 *
 * The default suite is the functional smoke in `e2e/functional/`: it boots the
 * real Vite dev server and drives the real app against an intercepted API, so
 * `pnpm test:e2e` runs with no Rust server, database or provider key.
 *
 * The perf benchmarks under `e2e/perf/` are opt-in (`PERF=1`), as their README
 * says; without that flag Playwright never collects them (their fixtures are
 * not part of the functional suite).
 *
 * `tsconfig.node.json` includes this file, so `pnpm typecheck` checks it too.
 */
import { defineConfig, devices } from '@playwright/test';

const port = Number(process.env.E2E_PORT ?? 4173);
const baseURL = process.env.E2E_BASE_URL ?? `http://127.0.0.1:${port}`;
const perf = process.env.PERF === '1';

export default defineConfig({
  testDir: './e2e',
  // Functional smoke by default; `PERF=1` also collects the perf benchmarks
  // (the perf README's invocations set it).
  testMatch: perf ? '**/*.spec.js' : '**/functional/**/*.spec.js',
  fullyParallel: true,
  forbidOnly: !!process.env.CI,
  retries: process.env.CI ? 2 : 0,
  workers: process.env.CI ? 2 : undefined,
  reporter: process.env.CI ? [['github'], ['html', { open: 'never' }]] : 'list',
  use: {
    baseURL,
    trace: 'on-first-retry',
    screenshot: 'only-on-failure',
  },
  projects: [{ name: 'chromium', use: { ...devices['Desktop Chrome'] } }],
  webServer: {
    // `exec` makes the shell BECOME Vite, so Playwright's teardown signal
    // reaches the process that owns the port. Through `pnpm dev` the server is
    // a grandchild and can outlive the wrapper, leaving teardown waiting.
    command: `exec node ./node_modules/vite/bin/vite.js --port ${port} --strictPort`,
    url: baseURL,
    // A dev server already running on the port is reused locally; CI always
    // starts its own so the suite cannot borrow a stale build.
    reuseExistingServer: !process.env.CI,
    timeout: 120_000,
    // Pin OSS mode explicitly: a developer's .env.local pointing at a Supabase
    // project must not turn this smoke into a login test.
    env: {
      VITE_HOST_MODE: 'oss',
      VITE_SUPABASE_URL: '',
      VITE_SUPABASE_PUBLISHABLE_KEY: '',
    },
  },
});
