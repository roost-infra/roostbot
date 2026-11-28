// @ts-check
/**
 * Functional smoke: the app boots in OSS local-dev mode (the AuthContext
 * fallback that stands in for sign-in), opens a chat thread, sends a message,
 * and renders the assistant's streamed reply.
 *
 * The API is intercepted here: this suite proves the web app's own path —
 * shell gate → composer → POST → SSE frames → transcript render — without a
 * Rust server, database, or provider key.
 */
import { test, expect } from '@playwright/test';

const THREAD_ID = '11111111-1111-4111-8111-111111111111';
const WORKSPACE_ID = '22222222-2222-4222-8222-222222222222';
const RUN_ID = '33333333-3333-4333-8333-333333333333';
const TURN_ID = '44444444-4444-4444-8444-444444444444';
const ITEM_ID = '55555555-5555-4555-8555-555555555555';
const USER_TEXT = 'Hello from the e2e smoke';
const REPLY = 'The smoke test reached the chat transcript.';
const NOW = '2026-01-01T00:00:00Z';

const USER_ID = '66666666-6666-4666-8666-666666666666';

function user() {
  return {
    user_id: USER_ID,
    email: 'e2e@example.com',
    name: 'E2E Smoke',
    locale: 'en-US',
    timezone: 'America/Los_Angeles',
    // A deployment that serves its default model: the setup gate stays open.
    deployment_serves: true,
    access_tier: 0,
    created_at: NOW,
    updated_at: NOW,
  };
}

function workspace() {
  return {
    workspace_id: WORKSPACE_ID,
    name: 'E2E workspace',
    is_home: false,
    status: 'running',
    created_at: NOW,
    updated_at: NOW,
  };
}

function thread() {
  return {
    thread_id: THREAD_ID,
    workspace_id: WORKSPACE_ID,
    title: 'E2E smoke',
    llm_model: null,
    subagents_allowed: false,
    reasoning_effort: null,
    fast_mode: null,
    created_at: NOW,
    updated_at: NOW,
  };
}

function usage() {
  return {
    turns: 0,
    input_tokens: 0,
    output_tokens: 0,
    cache_read_tokens: 0,
    context_window: 128000,
  };
}

/** One SSE frame; `streamFetch` reads `id:`, `event:` and `data:` lines. */
function sseFrame(seq, type, payload) {
  const frame = { run_id: RUN_ID, thread_id: THREAD_ID, seq, type, ...payload };
  return `id: run:${RUN_ID}#${seq}\nevent: ${type}\ndata: ${JSON.stringify(frame)}\n\n`;
}

/**
 * The reply stream. `item_delta` carries the text; `item_completed` closes the
 * bubble (the projector deliberately does not repeat the full text there).
 */
function replyStream() {
  const chunks = REPLY.match(/.{1,12}/gs) ?? [REPLY];
  let seq = 1;
  let body = '';
  body += sseFrame(seq++, 'turn_started', { turn_id: TURN_ID });
  body += sseFrame(seq++, 'item_started', {
    item: {
      id: ITEM_ID,
      turn_id: TURN_ID,
      status: 'started',
      type: 'agent_message',
      text: '',
    },
  });
  for (const chunk of chunks) {
    body += sseFrame(seq++, 'item_delta', { item_id: ITEM_ID, delta: chunk });
  }
  body += sseFrame(seq++, 'item_completed', {
    item: {
      id: ITEM_ID,
      turn_id: TURN_ID,
      status: 'completed',
      type: 'agent_message',
      text: REPLY,
    },
  });
  body += sseFrame(seq, 'turn_completed', {
    turn_id: TURN_ID,
    status: 'completed',
    error: null,
    usage: { input_tokens: 12, output_tokens: 8, cache_read_tokens: 0 },
    token_totals: { input_tokens: 12, output_tokens: 8 },
  });
  return body;
}

/**
 * Intercept the app's API. Known endpoints get their real shapes; anything
 * else gets `{}` — the shell makes optional background reads (rooms, bots,
 * preferences…) that this smoke does not depend on.
 */
async function mockApi(page) {
  /** @type {{ userFetched: boolean, eventsFetched: boolean, sends: Record<string, unknown>[] }} */
  const seen = { userFetched: false, eventsFetched: false, sends: [] };

  await page.route('**/api/v1/**', async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    const method = request.method();
    const json = (body) => route.fulfill({ json: body });

    // Shell / chat read paths.
    if (method === 'GET' && path === '/api/v1/users/me') {
      seen.userFetched = true;
      return json({ user: user() });
    }
    if (method === 'GET' && path === '/api/v1/features') return json({ features: [] });
    if (method === 'GET' && path === '/api/v1/workspaces') {
      return json({ workspaces: [workspace()], total: 1 });
    }
    if (method === 'GET' && path === `/api/v1/workspaces/${WORKSPACE_ID}`) {
      return json(workspace());
    }
    if (method === 'GET' && path === `/api/v1/workspaces/home`) {
      return json({ ...workspace(), workspace_id: 'home', is_home: true });
    }
    if (method === 'GET' && path === '/api/v1/threads') {
      return json({ threads: [thread()], total: 1, limit: 20, offset: 0 });
    }
    // Thread detail and history share this route; `items` is what the history
    // reader wants, the rest is the thread row the direct link resolves.
    if (method === 'GET' && path === `/api/v1/threads/${THREAD_ID}`) {
      return json({ ...thread(), items: [], next_cursor: null, prev_cursor: null });
    }
    if (method === 'GET' && path === `/api/v1/threads/${THREAD_ID}/turns`) {
      return json({ thread_id: THREAD_ID, turns: [], retry_checkpoint_id: null });
    }
    if (method === 'GET' && path === `/api/v1/threads/${THREAD_ID}/status`) {
      return json({ can_reconnect: false, status: 'idle' });
    }
    if (method === 'GET' && path === `/api/v1/threads/${THREAD_ID}/usage`) {
      return json(usage());
    }
    if (method === 'GET' && path === `/api/v1/threads/${THREAD_ID}/commands`) {
      return json({ thread_id: THREAD_ID, commands: [] });
    }
    if (method === 'GET' && path === `/api/v1/threads/${THREAD_ID}/feedback`) {
      return json([]);
    }
    if (method === 'GET' && path === `/api/v1/artifacts/threads/${THREAD_ID}/queued-comments`) {
      return json({ comments: [] });
    }
    if (method === 'GET' && path === `/api/v1/threads/${THREAD_ID}/wakeups`) {
      return json({ wakeups: [] });
    }

    // A send answers 202 with the run to subscribe to, exactly like the API.
    if (method === 'POST' && path === `/api/v1/threads/${THREAD_ID}/messages`) {
      seen.sends.push(/** @type {Record<string, unknown>} */ (request.postDataJSON()));
      return route.fulfill({
        status: 202,
        headers: { 'Content-Location': `/api/v1/runs/${RUN_ID}` },
        body: '',
      });
    }
    if (method === 'GET' && path === `/api/v1/threads/${THREAD_ID}/events`) {
      seen.eventsFetched = true;
      return route.fulfill({
        status: 200,
        headers: { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache' },
        body: replyStream(),
      });
    }

    return json({});
  });

  return seen;
}

test('signed-in shell (OSS local-dev identity) -> chat -> streamed reply renders', async ({ page }) => {
  // The first-run guides are modal overlays; mark them seen before the app
  // boots so this smoke exercises the chat, not the tour. The onboarding mirror
  // key is per user and read synchronously while `/users/me` is in flight.
  await page.addInitScript((userId) => {
    localStorage.setItem('onboarding.guideOpen', '0');
    localStorage.setItem(
      `langalpha-onboarding-v1:${userId}`,
      JSON.stringify({
        pageIntrosSeen: { chat: 1, thread: 1, dashboard: 1 },
        lastSeenReleaseVersion: null,
        firstRunAt: null,
      }),
    );
  }, USER_ID);

  const seen = await mockApi(page);

  await page.goto(`/chat/t/${THREAD_ID}`);

  // The shell reads the signed-in user before mounting chat (the gate that a
  // platform build resolves through Supabase; OSS resolves through the local
  // dev identity).
  const textarea = page.locator('textarea');
  await expect(textarea).toBeVisible({ timeout: 30_000 });
  expect(seen.userFetched, 'the shell must resolve the current user first').toBe(true);

  const send = page.locator('button[aria-label="Send message"]');
  await textarea.fill(USER_TEXT);
  await expect(send).toBeEnabled({ timeout: 15_000 });
  await send.click();

  await expect(page.getByText(USER_TEXT).first()).toBeVisible();
  await expect(page.getByText(REPLY)).toBeVisible({ timeout: 10_000 });

  expect(seen.sends).toHaveLength(1);
  expect(seen.sends[0].message).toBe(USER_TEXT);
  expect(seen.eventsFetched, 'the view subscribes to the run it started').toBe(true);
});
