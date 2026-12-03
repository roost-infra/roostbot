/**
 * Chat messaging: send/retry/HITL/cancel streams, workflow + report-back
 * status, thread watch, reconnect, turns, and the v2 thread mux.
 */
import { api } from '@/api/client';
import type { ArtifactCommentSendFields, CommentSend, WorkflowRunStatus } from '@/types/api';
import type { CancelOutcome, HeldSteer } from '../cancelOutcome';
import { bearerTokenOf, refreshAccessToken } from '@/lib/authToken';
import { paths } from '@/lib/roostbot/endpoints';
import type { RoostbotItem } from '@/lib/roostbot/frames';
import { projectHistory } from '@/lib/roostbot/projectHistory';
import { PING_STREAM_BEAT_MS, RUN_STREAM_BEAT_MS, watchStreamSilence } from '@/lib/streamSilence';
import {
  baseURL,
  getAuthHeaders,
  streamFetch,
  streamRoostbot,
  postSSEStream,
  parseRunIdFromContentLocation,
  parseThreadIdFromContentLocation,
  type StreamResult,
} from './transport';

/**
 * Which part of the history a replay covers.
 *
 * dsalpha names the older turns by turn index (`before_turn`); roostbot pages
 * items by `seq` (`?before=<seq>`, exclusive). `beforeTurn` is kept for the
 * callers' sake, but there is no turning an index into a seq without reading
 * every page in between, so only an explicit `beforeSeq` pages back. See the
 * report's TODO.
 */
export interface ReplayPageRequest {
  /** The newest this many items. */
  limit?: number;
  /** Only turns older than this one (dsalpha's cursor; unused here — see above). */
  beforeTurn?: number;
  /** Only items older than this seq: the previous page's oldest `seq`. */
  beforeSeq?: number;
  signal?: AbortSignal;
}

/** `GET /threads/{id}`'s page, in the route's own shape (`threads.rs::get_thread`). */
export interface ThreadHistoryPage {
  items: RoostbotItem[];
  /** Exclusive seq cursor of the next page (older) / previous page (newer). */
  next_cursor?: number | null;
  prev_cursor?: number | null;
}

/**
 * One page of a thread's items — the history truth on our backend.
 *
 * `limit` / `before` are SQL-side cursors (`before` = items with `seq < before`,
 * so pages walk backwards from the newest page). The route caps `limit` at 200.
 */
export async function fetchThreadHistory(
  threadId: string,
  { limit, before, signal }: { limit?: number; before?: number; signal?: AbortSignal | null } = {},
): Promise<ThreadHistoryPage> {
  if (!threadId) throw new Error('Thread ID is required');
  const params = new URLSearchParams();
  if (limit != null) params.set('limit', String(limit));
  if (before != null) params.set('before', String(before));
  const query = params.toString();
  const path = paths.thread(threadId);
  const authHeaders = await getAuthHeaders();
  // Raw fetch, like every other stream/read here: the abort has to surface as an
  // `AbortError` the page paths can read (`replayHistory` distinguishes a stop
  // from a failure), and the auth headers are the shared ones.
  const response = await fetch(`${baseURL}${path}${query ? `?${query}` : ''}`, {
    method: 'GET',
    headers: { ...authHeaders },
    ...(signal ? { signal } : {}),
  });
  // A brand-new thread's read is a 404 the caller skips silently; it looks for
  // the status in the message (`streamFetch` throws the same shape for /replay).
  if (response.status === 404) throw new Error('HTTP error! status: 404');
  if (!response.ok) throw await httpFailure(response, 'GET', path);
  // A gateway's HTML error page is no page; only a JSON body can name items.
  const data = typeof response.json === 'function'
    ? await response.json().catch(() => ({} as Record<string, unknown>))
    : ({} as Record<string, unknown>);
  return {
    items: Array.isArray(data?.items) ? (data.items as RoostbotItem[]) : [],
    next_cursor: typeof data?.next_cursor === 'number' ? data.next_cursor : null,
    prev_cursor: typeof data?.prev_cursor === 'number' ? data.prev_cursor : null,
  };
}

/**
 * The thread's history, replayed through the **same** event stream shape a live
 * turn produces: `projectHistory` folds the items into `user_message` /
 * `message_chunk` / `tool_calls` / `tool_call_result` … and every one of them
 * goes to the same `onEvent` the live frames go to. A refresh therefore
 * rebuilds the transcript with one handler chain, not two.
 */
export async function replayThreadHistory(
  threadId: string,
  onEvent: (event: Record<string, unknown>) => void = () => {},
  { limit, beforeTurn, beforeSeq, signal }: ReplayPageRequest = {},
) {
  if (!threadId) throw new Error('Thread ID is required');
  // Nothing to page on: kept so the signature still takes dsalpha's cursor.
  void beforeTurn;
  try {
    const page = await fetchThreadHistory(threadId, { limit, before: beforeSeq, signal });
    for (const event of projectHistory(page.items, threadId)) onEvent(event);
    return { disconnected: false, aborted: false, contentLocation: null } as StreamResult;
  } catch (error) {
    // An aborted read is a stop, not a failure — the caller settles on the flag.
    const name = (error as { name?: string })?.name;
    if (name === 'AbortError' || name === 'CanceledError') {
      return { disconnected: false, aborted: true, contentLocation: null } as StreamResult;
    }
    throw error;
  }
}

/**
 * Thread settings stored on the thread a send creates. A send to an existing
 * thread leaves them alone: there they change only through PATCH /threads/{id}.
 */
export interface SendThreadSettings {
  subagentsAllowed?: boolean;
}

type OnStreamEvent = (event: Record<string, unknown>) => void;

/** What a send and a resume both carry besides their message. */
interface StreamTurnOptions {
  onEvent?: OnStreamEvent;
  llmModel?: string | null;
  reasoningEffort?: string | null;
  fastMode?: boolean | null;
  /** Called with the run id from the response headers, before the first
   *  event, so a disconnect that early still knows which run to rejoin. */
  onRunIdResolved?: ((runId: string, threadId: string | null) => void) | null;
  signal?: AbortSignal | null;
  requestKey?: string | null;
}

export interface SendChatMessageOptions extends StreamTurnOptions {
  additionalContext?: Record<string, unknown>[] | string | null;
  locale?: string;
  timezone?: string;
  checkpointId?: string | null;
  forkFromTurn?: number | null;
  /** On a fork, the thread's newest run as this view saw it: the server
   *  refuses the fork as stale when another run came since. */
  expectedLatestRunId?: string | null;
  platform?: string | null;
  threadSettings?: SendThreadSettings;
  /** Only steer a running turn: with none running the server refuses the
   *  send as `not_running` instead of starting one. */
  steerOnly?: boolean;
  /** File comments the message sends, which the server takes under the
   *  request key: a retransmit under the same key sends them once. The
   *  message is then the note typed with them, and may be empty. Where the
   *  person reads sets how much the agent answers in the chat and how much
   *  under each comment. */
  artifactComments?: CommentSend | null;
  /** Start this turn without the summary a cold thread would get first. */
  keepFullContext?: boolean;
}

export type SendHitlResponseOptions = StreamTurnOptions;

// A steer's POST answers once admission decides: at once while a turn runs,
// but held while a compaction finishes (the server's
// `admission_compaction_wait_timeout`, 260s by default) or a stopping turn
// tears down. The bound sits past those so a held steer is not taken for a
// failed one, and a link that never answers fails it, through the failed
// path, rather than holding the refused steers queued behind it forever.
const STEER_ANSWER_TIMEOUT_MS = 300_000;

/** `signal` with a deadline. Rejects as a `TimeoutError`, which no caller reads as a stop. */
function withDeadline(signal: AbortSignal | null, ms: number): AbortSignal {
  const deadline = AbortSignal.timeout(ms);
  if (!signal) return deadline;
  const either = new AbortController();
  for (const s of [signal, deadline]) {
    if (s.aborted) either.abort(s.reason);
    else s.addEventListener('abort', () => either.abort(s.reason), { once: true });
  }
  return either.signal;
}

export async function sendChatMessageStream(
  message: string,
  workspaceId: string,
  threadId: string | null = null,
  {
    onEvent = () => {},
    llmModel = null,
    onRunIdResolved = null,
    signal = null,
    steerOnly = false,
    threadSettings = {},
    additionalContext = null,
  }: SendChatMessageOptions = {},
) {
  const targetThread = threadId && threadId !== '__default__'
    ? threadId
    : await createThread(workspaceId, llmModel, signal);
  const authHeaders = await getAuthHeaders();
  // Skill contexts are a request-level `skills` list, not image context: the
  // Rust route ignores `type:"skills"` inside additional_context and resolves
  // only the top-level field. Without this lift every slash/market skill was
  // silently dropped (chart-annotation, equity-research, market-watch, …).
  const skills = Array.isArray(additionalContext)
    ? [...new Set(additionalContext.flatMap((context) => {
        if (!context || typeof context !== 'object') return [];
        const item = context as Record<string, unknown>;
        if (item.type === 'skills' && typeof item.name === 'string') return [item.name];
        if (item.type === 'skill' && typeof item.skillName === 'string') return [item.skillName];
        return [];
      }))].slice(0, 3)
    : [];
  const body: Record<string, unknown> = {
    message,
    ...(llmModel ? { model: llmModel } : {}),
    ...(skills.length > 0 ? { skills } : {}),
    // 图片/图表上下文：MarketView 截图后经路由 state 传到这里，
    // 后端只认 `type:"image"`（其余类型忽略）。不传等于把图丢了。
    ...(Array.isArray(additionalContext) && additionalContext.length > 0
      ? { additional_context: additionalContext }
      : {}),
    // Admission's mode, when a run is already going: our route reads it.
    ...(steerOnly ? { mode: 'steer' } : {}),
  };
  // `threadSettings.subagentsAllowed` / locale / timezone / request_key have no
  // field on our send body; they are the old backend's. Dropped until ours has
  // them (the route would ignore them, which hides a real difference).
  void threadSettings;

  let response: Response;
  try {
    response = await fetch(`${baseURL}${paths.messages(targetThread)}`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', ...authHeaders },
      body: JSON.stringify(body),
      ...(signal ? { signal } : {}),
    });
  } catch (error) {
    // A stop before the headers arrived is an intentional abort, not a failure:
    // the caller settles the send on the flag rather than showing an error.
    if ((error as { name?: string })?.name === 'AbortError') {
      return { disconnected: false, aborted: true, contentLocation: null } as StreamResult;
    }
    throw error;
  }
  if (!response.ok) throw await httpFailure(response, 'POST', paths.messages(targetThread));

  // 202 + `Content-Location: /api/v1/runs/{run_id}` when a run started. A send
  // the inbox took instead (`steered` / `queued`, while another run is going)
  // answers `{inbox_id, disposition}` with no location: there is no run of its
  // own to subscribe to, and the running stream delivers it.
  const contentLocation = response.headers.get('Content-Location');
  const runId = parseRunIdFromContentLocation(contentLocation);
  if (!runId) {
    // 202 with no run: the inbox took this send. The body says whether it was
    // steered into the live run or queued for the next one; without it the
    // caller would finalize an empty bubble and never attach to the run that
    // consumes the message.
    const body = typeof response.clone === 'function'
      ? await response.clone().json().catch(() => null) as { disposition?: unknown } | null
      : null;
    const disposition = body?.disposition;
    const queued = disposition === 'steered' || disposition === 'queued' || disposition === 'interrupted'
      ? disposition
      : undefined;
    return { disconnected: false, aborted: false, contentLocation, queued } as StreamResult;
  }

  const resolvedThread = parseThreadIdFromContentLocation(contentLocation) ?? targetThread;
  onRunIdResolved?.(runId, resolvedThread);

  // Subscribe to that run's frames. The route replays from seq 0 before going
  // live, so a run that started while the POST was answered loses nothing; a
  // run that already ended (404, past the hub's grace) falls back to its items.
  const url = `${paths.events(resolvedThread)}?run_id=${encodeURIComponent(runId)}`;
  try {
    const result = await streamRoostbot(
      url,
      { method: 'GET', headers: authHeaders, ...(signal ? { signal } : {}) },
      onEvent,
    );
    return { ...result, contentLocation };
  } catch (error) {
    if ((error as { status?: number })?.status !== 404) throw error;
    const page = await fetchThreadHistory(resolvedThread, {});
    for (const event of projectHistory(page.items, resolvedThread)) onEvent(event);
    return { disconnected: false, aborted: false, contentLocation } as StreamResult;
  }
}

/**
 * `POST /api/v1/threads` → the id of the thread a first message runs on.
 *
 * roostbot has no `POST /threads/messages`: a send addresses an existing
 * thread. The route answers 201 with `Content-Location: /api/v1/threads/{id}`
 * and the thread view as its body.
 */
async function createThread(
  workspaceId: string,
  model: string | null,
  signal: AbortSignal | null,
): Promise<string> {
  const authHeaders = await getAuthHeaders();
  const response = await fetch(`${baseURL}${paths.threads()}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders },
    body: JSON.stringify({
      ...(workspaceId ? { workspace_id: workspaceId } : {}),
      ...(model ? { model } : {}),
    }),
    ...(signal ? { signal } : {}),
  });
  if (!response.ok) throw await httpFailure(response, 'POST', paths.threads());
  // `Thread` serializes its id as `id` (our entity naming); the 201's
  // `Content-Location` also names the path, but the shared parser there is
  // pinned to the `/messages/…` stream shape and must keep answering null for
  // paths without it.
  const body = (await response.json().catch(() => ({}))) as { id?: unknown; thread_id?: unknown };
  const created = typeof body.id === 'string' ? body.id : body.thread_id;
  if (typeof created === 'string' && created) return created;
  throw new Error('thread create answered no thread id');
}

/** A non-2xx answer as the `{status, errorInfo}` shape the callers already read. */
async function httpFailure(response: Response, method: string, url: string) {
  let detail = '';
  let errorInfo: Record<string, unknown> | undefined;
  const text = await response.text().catch(() => '');
  try {
    const body = JSON.parse(text) as { detail?: unknown };
    if (body?.detail && typeof body.detail === 'object') {
      errorInfo = body.detail as Record<string, unknown>;
      detail = typeof errorInfo.message === 'string' ? errorInfo.message : text;
    } else {
      detail = typeof body?.detail === 'string' ? body.detail : text;
    }
  } catch {
    detail = text;
  }
  console.error(`[api] ${method} ${url} failed:`, response.status, detail);
  const error = new Error(detail || `HTTP error! status: ${response.status}`) as Error & {
    status?: number;
    errorInfo?: Record<string, unknown>;
  };
  error.status = response.status;
  if (errorInfo) error.errorInfo = errorInfo;
  return error;
}

/**
 * Answer one approval row and stream the run it resumes.
 *
 * `POST /api/v1/approvals/{approval_id}/answer` settles the row, materializes
 * the stopped call (`approve` / `approve_always`) or its `ok:false` refusal
 * (`deny`), then starts a **new** run. The 202's `Content-Location` names that
 * run: subscribing to the thread's events for it is how the continuation (the
 * tool call, its result, the model's follow-up) reaches the transcript.
 *
 * The card click settles independently of every other card: each row has its
 * own id, and no batched `hitl_response` is sent. Errors are left as the
 * `{status, errorInfo}` shape the callers branch on: 409 means the row was
 * already decided or timed out, 403 is someone else's thread.
 */
export async function sendApprovalAnswer(
  approvalId: string,
  decision: 'approve' | 'approve_always' | 'deny',
  message: string | null | undefined,
  threadId: string,
  {
    onEvent = () => {},
    onRunIdResolved = null,
    signal = null,
  }: {
    onEvent?: (event: Record<string, unknown>) => void;
    /** Fired once the 202 is in hand, before the first event: the caller can
     *  draw its continuation bubble knowing a run really started. */
    onRunIdResolved?: ((runId: string, threadId: string | null) => void) | null;
    signal?: AbortSignal | null;
  } = {},
): Promise<StreamResult> {
  const authHeaders = await getAuthHeaders();
  const reason = typeof message === 'string' ? message.trim() : '';
  let response: Response;
  try {
    response = await fetch(`${baseURL}${paths.approvalAnswer(approvalId)}`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', ...authHeaders },
      body: JSON.stringify({ decision, ...(reason ? { message: reason } : {}) }),
      ...(signal ? { signal } : {}),
    });
  } catch (error) {
    if ((error as { name?: string })?.name === 'AbortError') {
      return { disconnected: false, aborted: true, contentLocation: null };
    }
    throw error;
  }
  if (!response.ok) throw await httpFailure(response, 'POST', paths.approvalAnswer(approvalId));

  const contentLocation = response.headers.get('Content-Location');
  const runId = parseRunIdFromContentLocation(contentLocation);
  // The contract pins the header; a 202 without it cannot be followed.
  if (!runId) throw new Error('approval answer answered no run');
  onRunIdResolved?.(runId, threadId);
  // The body is the settled approval view; not needed here, but draining it
  // releases the connection before the SSE subscription opens.
  await response.text().catch(() => '');

  const url = `${paths.events(threadId)}?run_id=${encodeURIComponent(runId)}`;
  return await streamRoostbot(
    url,
    { method: 'GET', headers: authHeaders, ...(signal ? { signal } : {}) },
    onEvent,
  );
}

/**
 * Retry the thread's latest failed run as a new attempt on the same turn
 * (ADR 0023). The route validates that the named run is still the latest and
 * that it failed, then starts a **new turn** and answers `202` with the run's
 * `Content-Location` — no items are copied and no user message is written.
 * The client then subscribes to that run's events, the same way a send does.
 *
 * `runId` names the failed attempt, so a stale click is refused (409
 * `retry_stale`) rather than retrying a different one. The body carries only
 * that: attachments and widget context are not accepted on retry yet (ADR
 * 0023's cost), so the failed send's `additionalContext` is not sent.
 */
export async function sendRetryStream(
  workspaceId: string,
  threadId: string,
  onEvent: (event: Record<string, unknown>) => void = () => {},
  llmModel: string | null = null,
  reasoningEffort: string | null = null,
  fastMode: boolean | null = null,
  onRunIdResolved: ((runId: string, threadId: string | null) => void) | null = null,
  signal: AbortSignal | null = null,
  requestKey: string | null = null,
  runId: string | null = null,
  additionalContext: Record<string, unknown>[] | null = null,
  keepFullContext = false,
) {
  // The route takes only `run_id`; the rest of the signature is the failed
  // send's, kept so the caller can name the same attempt and options.
  void workspaceId;
  void llmModel;
  void reasoningEffort;
  void fastMode;
  void requestKey;
  void additionalContext;
  void keepFullContext;
  const path = paths.retry(threadId);
  const authHeaders = await getAuthHeaders();
  let response: Response;
  try {
    response = await fetch(`${baseURL}${path}`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', ...authHeaders },
      body: JSON.stringify(runId ? { run_id: runId } : {}),
      ...(signal ? { signal } : {}),
    });
  } catch (error) {
    // A stop before the headers arrived is an intentional abort, not a failure.
    if ((error as { name?: string })?.name === 'AbortError') {
      return { disconnected: false, aborted: true, contentLocation: null } as StreamResult;
    }
    throw error;
  }
  // 202 with the new attempt's location; 409 retry_stale / retry_not_failed /
  // turn_in_progress / retry_already_started arrive as `{status, errorInfo}`.
  if (!response.ok) throw await httpFailure(response, 'POST', path);
  const contentLocation = response.headers.get('Content-Location');
  const startedRunId = parseRunIdFromContentLocation(contentLocation);
  if (!startedRunId) return { disconnected: false, aborted: false, contentLocation } as StreamResult;
  onRunIdResolved?.(startedRunId, threadId);

  // Subscribe to the retry run's frames, replaying from seq 0. A run that
  // already ended (404, past the hub's grace) falls back to its items.
  const url = `${paths.events(threadId)}?run_id=${encodeURIComponent(startedRunId)}`;
  try {
    const result = await streamRoostbot(
      url,
      { method: 'GET', headers: authHeaders, ...(signal ? { signal } : {}) },
      onEvent,
    );
    return { ...result, contentLocation };
  } catch (error) {
    if ((error as { status?: number })?.status !== 404) throw error;
    const page = await fetchThreadHistory(threadId, {});
    for (const event of projectHistory(page.items, threadId)) onEvent(event);
    return { disconnected: false, aborted: false, contentLocation } as StreamResult;
  }
}

export { isNoOpCancellation } from '../cancelOutcome';
export type { CancelNoOpState, CancelOutcome, HeldSteer } from '../cancelOutcome';

/**
 * Stop a thread's turn.
 *
 * roostbot's stop is `POST /threads/{id}/turns/{turn_id}/interrupt`: 202
 * `{run_id, state:"cancelling"}` for a turn still in flight, 200
 * `{state:"finished", status}` when it is already over. It is **cooperative**
 * (the route only sets the run's cancel flag), so `cancelled: true` here means
 * "asked", and the turn's own `turn_completed{cancelled}` frame is what settles
 * the transcript.
 *
 * `turnId` is optional: without it the thread's newest turn is the target,
 * resolved from its newest item. That is a read before the write — two round
 * trips instead of one — and it can target a run that just started, which the
 * route answers as `finished` (a benign no-op). `runId` is the run the caller
 * means to stop: the answer names the run actually stopped, so a mismatch says
 * the write landed on another run.
 *
 * Resolving is not proof of a stop — read {@link CancelOutcome.cancelled}.
 */
export async function cancelWorkflow(
  threadId: string,
  runId: string | null = null,
  turnId: string | null = null,
): Promise<CancelOutcome> {
  if (!threadId) throw new Error('Thread ID is required');
  const targetTurn = turnId ?? await latestTurnId(threadId);
  if (!targetTurn) {
    // Nothing has ever run on this thread: there is nothing to stop.
    return { cancelled: false, state: 'no_active_run', message: 'thread has no turn', thread_id: threadId };
  }
  try {
    // Bound the request: the shared client sets no global timeout, so a
    // network-level hang would block the stop path for the browser's ~60s.
    const { data } = await api.post(paths.interrupt(threadId, targetTurn), undefined, { timeout: 5000 });
    const state = (data as { state?: string })?.state;
    const stoppedRun = (data as { run_id?: string })?.run_id;
    if (state === 'cancelling') {
      // The route stopped the newest turn's run; if the caller named another run,
      // the turn it meant was already over and this write landed on a later one.
      const mismatch = runId !== null && stoppedRun !== undefined && stoppedRun !== runId;
      return {
        cancelled: true,
        thread_id: threadId,
        message: mismatch ? `cancelling ${stoppedRun} (asked to stop ${runId})` : `cancelling ${stoppedRun ?? ''}`.trim(),
        // Steers the server hands back have no equivalent here yet: our route
        // keeps them in the inbox for the next turn (T9), it does not return them.
        returned_steers: [],
      };
    }
    return {
      cancelled: false,
      state: 'already_finished',
      message: typeof (data as { status?: unknown })?.status === 'string'
        ? String((data as { status?: unknown }).status)
        : 'finished',
      thread_id: threadId,
    };
  } catch (error) {
    // 404 turn_not_found / thread_not_found: the turn (or thread) is gone, which
    // is the same benign "nothing left to stop" the old route answered 200 for.
    const status = (error as { status?: number })?.status ?? (error as { response?: { status?: number } })?.response?.status;
    if (status === 404) {
      return { cancelled: false, state: 'run_not_found', message: 'turn not found', thread_id: threadId };
    }
    throw error;
  }
}

/** The thread's newest turn: its newest item names it (`seq` is the read order). */
async function latestTurnId(threadId: string): Promise<string | null> {
  const page = await fetchThreadHistory(threadId, { limit: 1 });
  const newest = page.items[page.items.length - 1];
  const turn = newest?.turn_id;
  return typeof turn === 'string' && turn ? turn : null;
}

/**
 * The report-back slice shared by {@link ReportBackStatusResponse} and
 * {@link WorkflowStatusResponse}. `pending_report_back` is TRI-STATE — decode it
 * with {@link decodeReportBackSignal}, never branch on the raw `boolean | null`.
 */
interface ThreadReportBackStatus {
  // true=pending, false=drained, null=the backend's own Redis read failed.
  pending_report_back: boolean | null;
  report_back_run_id: string | null;
  // Recently DRAINED report-back run ids, newest first (last ~10, 15-min TTL).
  // A drained turn's live pointer is deleted server-side, so this list is the
  // only way a client that missed the wake discovers the turn. Optional: older
  // backends omit it.
  recent_report_back_run_ids?: string[];
  // Live tail-subagent writers on a PTC thread (producer-undecided signal):
  // a task report-back only becomes `pending` once its subagent completes, so
  // while this list is non-empty an `idle` read must not be taken as drained.
  // Optional: older backends and a dispatching thread's slice omit it.
  active_tasks?: string[];
  // The thread's background commands still running. Each one's end can start
  // a turn of its own, so they keep the watch armed, but owe nothing the tray
  // names: their rows are there. Optional: older backends omit it.
  active_commands?: string[];
  // The dispatched threads still owed, oldest first; null when the read
  // failed. [] can come with a pending report: a PTC thread's slice names the
  // analysts its hand-offs went to but not its own subagents, and a thread in
  // a deleted workspace or another owner's has no label. Optional: older
  // backends omit it.
  owed_threads?: ReportBackOwedThread[] | null;
  // Whose reports are owed, so the tray names what it waits on; null when the
  // read failed. Optional: older backends omit it.
  owed_report_kinds?: OwedReportKind[] | null;
}

/** Whose report a thread is owed: a subagent's, a background command's, or
 *  an Analyst's. */
export type OwedReportKind = 'task' | 'command' | 'analyst';

/** What a status read in hand says is owed, which an arm seeds the watch with. */
export type OwedReportsRead = Pick<Partial<ThreadReportBackStatus>, 'owed_threads' | 'owed_report_kinds'>;

/** A dispatched thread that has yet to report back to the thread that sent it. */
export interface ReportBackOwedThread {
  thread_id: string;
  workspace_id: string;
  workspace_name: string;
  title: string | null;
}

// Decoding lives in a dependency-free module (usable where `./api` is mocked);
// re-exported here for the API boundary.
export { decodeReportBackSignal, shouldArmReportBack } from '../reportBackSignal';

export type { ReportBackSignal } from '../reportBackSignal';

/** Tokens a thread has used, as the server counts them. */
export type ThreadTokenTotals = { input_tokens: number; output_tokens: number };

/**
 * What a thread's next send summarizes before it runs (`next_summary` on the
 * status and on a run's closing frame): the context at its threshold, which
 * nothing skips; a long thread after a break, once the provider's cache
 * expires at `at`, which a send can skip (`keepFullContext`); or a summary
 * that runs from `at` as a break's does, or at once without one, but cannot
 * be skipped. `at` and `now`, the time of the reading, are epoch ms on the
 * server's clock.
 */
type From = { at: number; now: number };
export type NextSummary = { reason: 'threshold' } | ({ reason: 'cold' } & From) | { reason: 'rebuild' } | ({ reason: 'rebuild' } & From);

/** Full workflow status for a thread (the `/status` response); the report-back
 *  fields are optional here (the full status may omit them). */
export type WorkflowStatusResponse = Partial<ThreadReportBackStatus> & {
  can_reconnect: boolean;
  // Backend's public run vocabulary, plus `'error'` — a client-only sentinel the
  // reconnect flow synthesizes when the `/status` fetch itself fails.
  status: WorkflowRunStatus | 'error';
  active_tasks?: string[];
  is_shared?: boolean;
  run_id?: string | null;
  // Highest persisted turn_index for the thread (terminal AND live threads).
  // null = no persisted turns (or the backend's DB read failed); absent on
  // older backends. The staleness signal for cached views whose missed run
  // already finished (can_reconnect=false carries no run_id to compare).
  latest_turn_index?: number | null;
  // Tokens the thread has used, over every model call of every run except the
  // live one, whose calls the reconnect replays from its stream. null when the
  // backend's read failed.
  token_totals?: ThreadTokenTotals | null;
  next_summary?: NextSummary | null;
  // The user's steers an errored turn left queued, oldest first: the next
  // turn on the thread reads them. Absent on older backends.
  pending_steers?: HeldSteer[];
  [key: string]: unknown;
};

/**
 * Get the current status of a workflow for a thread
 * @param {string} threadId - The thread ID to check
 * @param {number} [options.timeout] - Bound the read; the shared API client sets none
 * @returns {Promise<WorkflowStatusResponse>} Workflow status with can_reconnect, status, etc.
 */
export async function getWorkflowStatus(
  threadId: string,
  options: { timeout?: number } = {},
): Promise<WorkflowStatusResponse> {
  if (!threadId) throw new Error('Thread ID is required');
  const { data } = await api.get(`/api/v1/threads/${threadId}/status`, { timeout: options.timeout });
  return data;
}

/** Cheap report-back-only slice of {@link getWorkflowStatus}. */
export interface ReportBackStatusResponse extends ThreadReportBackStatus {
  thread_id: string;
}

/**
 * Fetch only the report-back fields of a thread's status (`?fields=report_back`
 * skips the checkpoint / background-task / share reads the full status does).
 * This is the slice the report-back watch's reconcile loop polls.
 */
export async function getReportBackStatus(
  threadId: string,
): Promise<ReportBackStatusResponse> {
  if (!threadId) throw new Error('Thread ID is required');
  const { data } = await api.get(`/api/v1/threads/${threadId}/status`, {
    params: { fields: 'report_back' },
  });
  return data;
}

/** One dispatched thread's liveness slice (the cheap, batchable status read). */
export interface DispatchLiveness {
  thread_id: string;
  status: string;
  run_id: string | null;
  can_reconnect: boolean;
  /** ISO start of the thread's latest run, live or settled. */
  run_started_at?: string | null;
  /** ISO time that run settled; null while it is live. */
  run_finished_at?: string | null;
  /** ISO time the thread's latest turn started or settled, whoever sent it. */
  last_activity_at?: string | null;
  /** The thread's title; null until it is named. */
  title?: string | null;
  /** The current name of the thread's workspace. */
  workspace_name?: string | null;
}

/** A run read by its id beside the threads: one asked for, or the run that
 *  took in a steer asked for. */
export interface DispatchRunLiveness {
  run_id: string;
  thread_id: string;
  /** The same public vocabulary as a thread's row. */
  status: string;
  run_started_at?: string | null;
  /** Null while the run is live. */
  run_finished_at?: string | null;
}

/**
 * A hand-off's steer into a run already going, read by its id: `taken` by the
 * run it names, whose view is in `runs` whether it was asked for or not,
 * `queued` until a run takes it in, or `dropped` once it settled with none.
 */
export interface DispatchSteerLiveness {
  steer_id: string;
  thread_id: string;
  state: 'taken' | 'queued' | 'dropped';
  /** Set exactly when the steer was taken. */
  run_id: string | null;
}

/** One batched read: each thread's latest run, the runs asked for by id with
 *  the run of each steer taken, and the steers asked for. */
export interface HandoffLiveness {
  liveness: DispatchLiveness[];
  runs: DispatchRunLiveness[];
  steers: DispatchSteerLiveness[];
}

/** What one liveness read asks about, by id: threads for their latest run,
 *  runs on their own, and steers for the run that took each in. */
export interface LivenessAsk {
  threads: readonly string[];
  runs: readonly string[];
  steers: readonly string[];
}

/** The most ids of each kind the liveness route reads per request; it drops the rest. */
const LIVENESS_IDS_PER_REQUEST = 100;

/**
 * Batched liveness for a turn's hand-offs: one request resolves the latest run
 * of many dispatched threads, and any runs and steers named by id, at once,
 * replacing N per-card `/status` polls. Foreign/unknown/expired ids are
 * omitted from the response. Resolves empty without a request when nothing is
 * asked.
 */
export async function getHandoffLiveness({ threads, runs, steers }: LivenessAsk): Promise<HandoffLiveness> {
  const batches = Math.ceil(Math.max(threads.length, runs.length, steers.length) / LIVENESS_IDS_PER_REQUEST);
  const pages = await Promise.all(Array.from({ length: batches }, async (_, i) => {
    const start = i * LIVENESS_IDS_PER_REQUEST;
    const page = (all: readonly string[]) => all.slice(start, start + LIVENESS_IDS_PER_REQUEST).join(',');
    const [ids, runIds, steerIds] = [page(threads), page(runs), page(steers)];
    const { data } = await api.get('/api/v1/threads/dispatches/liveness', {
      params: {
        ...(ids ? { ids } : {}),
        ...(runIds ? { runs: runIds } : {}),
        ...(steerIds ? { steers: steerIds } : {}),
      },
    });
    return {
      liveness: (data?.liveness ?? []) as DispatchLiveness[],
      runs: (data?.runs ?? []) as DispatchRunLiveness[],
      steers: (data?.steers ?? []) as DispatchSteerLiveness[],
    };
  }));
  return {
    liveness: pages.flatMap((p) => p.liveness),
    runs: pages.flatMap((p) => p.runs),
    steers: pages.flatMap((p) => p.steers),
  };
}

// SSE event name of a report-back wake on GET /threads/{id}/watch. Contract:
// must match report_back.WAKE_EVENT (src/server/handlers/chat/report_back.py).
const REPORT_BACK_WAKE_EVENT = 'workflow_started';

// State-on-attach frame the backend emits once per /watch subscription (same
// JSON as /status?fields=report_back). Contract: report_back.SNAPSHOT_EVENT.
const WATCH_SNAPSHOT_EVENT = 'watch_snapshot';

/**
 * Watch a thread for new workflow activity via SSE (Redis pub/sub backed).
 * Returns an AbortController so the caller can close the connection.
 * Calls onWorkflowStarted(payload) when the backend signals a new workflow;
 * the payload carries the started run_id (e.g. a Chief of Staff report-back run) so the
 * caller can attach to that exact run directly.
 * @param {string} threadId - The thread ID to watch
 * @param {Function} onWorkflowStarted - Callback when new workflow is detected
 * @param {Function} onClosed - Callback for a non-deliberate final close (backend
 *   timeout / drop / retries spent) — never after a caller-initiated abort
 * @param {Function} onResubscribed - Callback each time the IN-LOOP retry lands a
 *   fresh subscription after a transient error; wakes published during that gap
 *   are lost (pub/sub, no replay), so the caller should run a catch-up pull.
 *   Distinct from onClosed, which still fires exactly once at the final close.
 * @param {Function} onSnapshot - Callback for the state-on-attach frame the
 *   backend emits once per subscription; carries the report-back status slice,
 *   making every (re)subscribe gapless without a /status round-trip.
 * @returns {{ abort: AbortController }} - Call abort.abort() to stop watching
 */
export function watchThread(
  threadId: string,
  onWorkflowStarted: (
    payload?: { run_id?: string | null; needs_input?: string | null; cleared?: boolean },
  ) => void | Promise<void>,
  onClosed?: () => void,
  onResubscribed?: () => void,
  onSnapshot?: (status: ReportBackStatusResponse) => void | Promise<void>,
): { abort: AbortController } {
  const abort = new AbortController();
  const MAX_RETRIES = 2;
  // One rotation per subscription, so a token the server keeps refusing cannot
  // turn the retry budget into a burst of them.
  let authRetried = false;

  (async () => {
    try {
      // The auth rotation below rides this loop but must not be paid for out of
      // it: spending an iteration on it would leave a genuinely flaky network
      // one retry instead of `MAX_RETRIES`. `authRetried` caps the extension at
      // one, so the loop still terminates. Counted as an extra turn rather than
      // by winding `attempt` back, because `attempt` is also what tells a
      // re-subscribe from the first one for `onResubscribed`.
      const lastAttempt = () => MAX_RETRIES + (authRetried ? 1 : 0);
      for (let attempt = 0; attempt <= lastAttempt(); attempt++) {
        if (abort.signal.aborted) return;
        try {
          const authHeaders = await getAuthHeaders();
          const res = await fetch(`${baseURL}/api/v1/threads/${threadId}/watch`, {
            method: 'GET',
            headers: { ...authHeaders },
            signal: abort.signal,
          });

          // `fetch` does not throw on an HTTP status, so an auth failure never
          // reaches the catch below and never spends a retry -- the loop's
          // budget is only ever available to network errors. Rotate the token
          // this request actually carried and re-subscribe with whatever comes
          // back. When nothing better is available the fall-through below ends
          // the subscription, and the caller's own paced re-subscribe takes it
          // from there rather than this loop spinning on a refused token.
          if (res.status === 401 && !authRetried) {
            authRetried = true;
            if (await refreshAccessToken(bearerTokenOf(authHeaders.Authorization))) continue;
          }

          if (!res.ok || !res.body) return;

          // A retry attempt (not the initial subscribe) just re-established the
          // stream: surface it so the caller can reconcile the gap. Fired AFTER
          // the response is known good, so a hard-failing endpoint (the `return`
          // above) never reports a phantom recovery.
          if (attempt > 0) onResubscribed?.();

          const reader = res.body.getReader();
          const decoder = new TextDecoder();
          let buffer = '';

          while (true) {
            const { done, value } = await reader.read();
            if (done) break;
            buffer += decoder.decode(value, { stream: true });
            // Process only COMPLETE SSE frames (terminated by a blank line). A
            // single frame can arrive split across reads, so reacting on the first
            // sight of the event name would race a half-buffered `data:` line and
            // parse partial JSON — losing the run_id and forcing the caller down a
            // /status fallback that, for a fast report-back, has already been torn
            // down. Splitting on the frame terminator guarantees the data line is
            // whole before we read the run_id.
            // Per the SSE spec, multiple data: lines join with a newline —
            // collect them all (mirroring streamFetch above) so a multi-line
            // payload stays parseable instead of truncating to the first line
            // and corrupting the JSON. Backend frames are single-line today;
            // this is resilience.
            const parseFrameData = (frame: string): unknown => {
              const dataLines: string[] = [];
              for (const raw of frame.split('\n')) {
                if (raw.startsWith('data:')) dataLines.push(raw.slice(5).trim());
              }
              if (!dataLines.length) return null;
              try {
                return JSON.parse(dataLines.join('\n'));
              } catch {
                return null; // payload-less / malformed — caller falls back to /status
              }
            };
            let sep: number;
            while ((sep = buffer.indexOf('\n\n')) >= 0) {
              const frame = buffer.slice(0, sep);
              buffer = buffer.slice(sep + 2);
              // State-on-attach snapshot: deliver the status slice directly.
              if (frame.includes(`event: ${WATCH_SNAPSHOT_EVENT}`)) {
                const snapshot = parseFrameData(frame);
                if (snapshot) await onSnapshot?.(snapshot as ReportBackStatusResponse);
                continue;
              }
              // Skip keepalive pings / timeout frames — only the wake carries a run_id.
              if (!frame.includes(`event: ${REPORT_BACK_WAKE_EVENT}`)) continue;
              // Pull the run_id out of the event's data line so the caller can
              // attach to that exact run without a /status round-trip.
              const payload = (parseFrameData(frame) ?? {}) as {
                run_id?: string | null;
                needs_input?: string | null;
                cleared?: boolean;
              };
              // PERSISTENT: do NOT cancel + return after the first wake — N
              // dispatched PTCs wake separately, and a re-subscribe would lose
              // wake #2+. Awaiting `onWorkflowStarted` (which blocks until that
              // run's stream finishes) naturally serializes the chain.
              await onWorkflowStarted({
                run_id: payload.run_id ?? null,
                needs_input: payload.needs_input ?? null,
                cleared: payload.cleared === true,
              });
            }
          }
          return; // Backend closed the stream (30-min cap / disconnect).
        } catch (err: unknown) {
          if ((err as Error).name === 'AbortError') return;
          if (attempt < lastAttempt()) {
            await new Promise((r) => setTimeout(r, 1000 * (attempt + 1)));
          }
        }
      }
    } finally {
      // Signal a non-deliberate close (backend timeout / drop / retries spent) so
      // the caller can clear its abort ref and let a future re-arm re-subscribe.
      // A caller-initiated abort already tore everything down — skip it.
      if (!abort.signal.aborted) onClosed?.();
    }
  })();

  return { abort };
}

/**
 * Reconnect to an in-progress workflow stream (replays buffered events, then live stream).
 *
 * When ``runId`` is provided, the backend targets the exact per-run Redis
 * stream key (``workflow:stream:{tid}:{rid}``). When omitted, the backend
 * falls back to the latest run on the thread.
 *
 * @param {string} threadId - The thread ID to reconnect to
 * @param {string|null} runId - The specific run to target; null = latest
 * @param {number|null} lastEventId - Last received event ID for deduplication
 * @param {Function} onEvent - Callback for each SSE event
 * @param {AbortSignal|null} signal - Abort the reader on a user stop
 */
export async function reconnectToWorkflowStream(
  threadId: string,
  runId: string | null = null,
  lastEventId: number | null = null,
  onEvent: (event: Record<string, unknown>) => void = () => {},
  signal: AbortSignal | null = null
) {
  if (!threadId) throw new Error('Thread ID is required');
  const params = new URLSearchParams();
  if (runId) params.set('run_id', runId);
  if (lastEventId != null) params.set('last_event_id', String(lastEventId));
  const query = params.toString();
  const queryParam = query ? `?${query}` : '';
  const authHeaders = await getAuthHeaders();
  return await streamFetch(
    `/api/v1/threads/${threadId}/messages/stream${queryParam}`,
    { method: 'GET', headers: { ...authHeaders }, ...(signal ? { signal } : {}) },
    onEvent,
    undefined,
    { beatMs: RUN_STREAM_BEAT_MS },
  );
}

/**
 * Fetch turn-boundary checkpoint IDs for a thread.
 * Used lazily (on-demand) when user clicks Edit or Regenerate on a message.
 * @param {string} threadId - The thread ID
 * @returns {Promise<{thread_id: string, turns: Array<{turn_index: number, edit_checkpoint_id: string|null, regenerate_checkpoint_id: string}>}>}
 */
export async function fetchThreadTurns(threadId: string) {
  if (!threadId) throw new Error('Thread ID is required');
  const { data } = await api.get(`/api/v1/threads/${threadId}/turns`);
  return data;
}

/**
 * Raw line-oriented reader for the multiplexed thread stream
 * (`GET /threads/{id}/stream?contract=v2`). The mux client parses SSE blocks
 * itself — it needs the `run:<run_id>#<entry_id>` cursor id line that
 * streamFetch's parser would mangle — so this helper only owns transport:
 * base URL, auth headers, abort, and line splitting.
 * Resolves on server close; throws on HTTP error or network failure.
 */
export async function openThreadMuxStream(
  threadId: string,
  cursors: string | null,
  onLine: (line: string) => void,
  signal: AbortSignal,
  sinceAgeS = 0,
  openTurn = false,
): Promise<void> {
  if (!threadId) throw new Error('Thread ID is required');
  const authHeaders = await getAuthHeaders();
  let qs = cursors ? `&cursors=${encodeURIComponent(cursors)}` : '';
  // Knowledge-horizon age: how far the client's snapshot/last-frame lags
  // this connect. The server widens its settled-run catch-up window by it.
  if (sinceAgeS > 0) qs += `&since_age_s=${Math.ceil(sinceAgeS)}`;
  // Drain the executing turn's settled runs, which no history load holds.
  if (openTurn) qs += '&open_turn=true';
  const res = await fetch(
    `${baseURL}/api/v1/threads/${threadId}/stream?contract=v2${qs}`,
    {
      method: 'GET',
      headers: { ...authHeaders },
      signal,
    },
  );
  if (!res.ok) {
    const err: Error & { status?: number } = new Error(
      `mux stream HTTP ${res.status}`,
    );
    err.status = res.status;
    throw err;
  }
  const reader = res.body!.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  let silent = false;
  let silentOnReturn = false;
  const silence = watchStreamSilence(PING_STREAM_BEAT_MS, (onReturn) => {
    silent = true;
    silentOnReturn = onReturn;
    void reader.cancel().catch(() => undefined);
  });
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      silence.heard();
      buffer += decoder.decode(value, { stream: true });
      const lines = buffer.split('\n');
      buffer = lines.pop() || '';
      for (const line of lines) onLine(line);
    }
  } finally {
    silence.stop();
  }
  // The caller's retry resumes from its cursors, as after any other drop. Coming
  // back to a dead socket says nothing against the link, so it ends the read as a
  // close does, or each app switch would lengthen the wait after the next.
  if (silentOnReturn) return;
  if (silent) throw new Error('mux stream went silent');
  if (buffer) onLine(buffer);
}

/**
 * Send a message/instruction to a running background subagent.
 * @param {string} threadId - The thread ID
 * @param {string} taskId - The subagent task ID (e.g., 'k7Xm2p')
 * @param {string} content - The instruction to send
 * @param {string} inputId - The caller's id for it, echoed by the frame that delivers or returns it
 * @returns {Promise<Object>} { success, tool_call_id, display_id, queue_position, input_id }
 */
export async function sendSubagentMessage(threadId: string, taskId: string, content: string, inputId: string) {
  if (!threadId) throw new Error('Thread ID is required');
  if (!taskId) throw new Error('Task ID is required');
  const { data } = await api.post(
    `/api/v1/threads/${threadId}/tasks/${taskId}/messages`,
    { content, input_id: inputId }
  );
  return data;
}

/**
 * Durable terminal state of a single subagent task from the run ledger.
 * Used to hydrate a stale detail view (a settled task whose live stream
 * drained while the tab was backgrounded) without a full thread reload.
 * @returns { task_id, status, error } — status/error null when no ledgered run.
 */
export async function getSubagentTaskStatus(
  threadId: string,
  taskId: string,
): Promise<{
  task_id: string;
  status: string | null;
  error: string | null;
  last_activity_ms?: number | null;
  /** The latest run's id, which its facts are filed under beside the ones
   *  the stream and replay found. */
  run_id?: string | null;
  /** The latest run's ledger bounds (epoch ms); no finish while it runs. */
  started_ms?: number | null;
  finished_ms?: number | null;
  /** That run's model, present only when it was not its launcher's. */
  model?: { id: string; provider: string };
}> {
  const { data } = await api.get(
    `/api/v1/threads/${threadId}/tasks/${taskId}/status`,
  );
  return data;
}

/**
 * On-demand checkpoint transcript for one subagent task. Serves drill-in
 * views for tasks replay never projects as lanes (workflow children).
 * Items are the same SSE-shaped events replay emits.
 */
export async function getSubagentTaskHistory(
  threadId: string,
  taskId: string,
): Promise<{
  task_id: string;
  items: Array<{ event: string; data: Record<string, unknown> }>;
}> {
  const { data } = await api.get(
    `/api/v1/threads/${threadId}/tasks/${taskId}/history`,
  );
  return data;
}

/** Stop one background task (e.g. a workflow run) without cancelling the turn. */
export async function cancelSubagentTask(
  threadId: string,
  taskId: string,
): Promise<CancelOutcome> {
  const { data } = await api.post(
    `/api/v1/threads/${threadId}/tasks/${taskId}/cancel`,
  );
  return data;
}

/**
 * List files in a workspace sandbox
 * @param {string} workspaceId
 * @param {string} dirPath - e.g. "results"
 */
export async function listWorkspaceFiles(
  workspaceId: string,
  dirPath: string = 'results',
  { autoStart = false, includeSystem = false }: { autoStart?: boolean; includeSystem?: boolean } = {}
) {
  const { data } = await api.get(`/api/v1/workspaces/${workspaceId}/files`, {
    params: { path: dirPath, include_system: includeSystem, auto_start: autoStart, wait_for_sandbox: autoStart },
  });
  return data; // { workspace_id, path, files: [...] }
}

/**
 * Resume an interrupted workflow with the user's answers (a question, a
 * proposal, a tool approval, a credit pause), keyed by interrupt id, e.g.
 * `{ [interruptId]: { decisions: [{ type: 'approve' }] } }`.
 */
export async function sendHitlResponse(
  hitlResponse: Record<string, unknown>,
  workspaceId: string,
  threadId: string,
  {
    onEvent = () => {},
    llmModel = null,
    reasoningEffort = null,
    fastMode = null,
    onRunIdResolved = null,
    signal = null,
    requestKey = null,
  }: SendHitlResponseOptions = {},
) {
  const body: Record<string, unknown> = {
    workspace_id: workspaceId,
    messages: [],
    hitl_response: hitlResponse,
  };
  if (llmModel) body.llm_model = llmModel;
  if (reasoningEffort) body.reasoning_effort = reasoningEffort;
  if (fastMode != null) body.fast_mode = fastMode;
  if (requestKey) body.request_key = requestKey;
  return await postSSEStream(`/api/v1/threads/${threadId}/messages`, body, { onEvent, onRunIdResolved, signal });
}
