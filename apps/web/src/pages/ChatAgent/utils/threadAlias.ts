/**
 * Old and hand-written chat links put a thread id where the route reads a
 * workspace id (`/chat/:workspaceId`). The workspace detail's 404 is not an
 * answer to "does this id name a thread?" — only the threads API is, and the
 * backend exposes it for exactly this question (`GET /api/v1/threads/{id}`:
 * 200 names the thread and its workspace, 404 says no thread has the id).
 *
 * The decision lives here, as a pure function, so the route component stays
 * render code and the rule is testable without a browser.
 */
import { apiErrorStatus } from '@/api/errors';

export type ThreadAliasOutcome =
  /** The id names a thread: `/chat/t/{threadId}` is where the link belongs. */
  | { kind: 'thread'; threadId: string; workspaceId: string | null }
  /** No thread has this id either: the link names nothing. */
  | { kind: 'missing' }
  /** The probe failed in a way that says nothing about existence. */
  | { kind: 'unavailable' };

function recordOf(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === 'object' ? (value as Record<string, unknown>) : null;
}

function nonEmptyString(value: unknown): string | null {
  return typeof value === 'string' && value.length > 0 ? value : null;
}

/**
 * The thread a `GET /threads/{id}` body names. The route answers with the
 * canonical `thread_id` and `workspace_id` at the top level, and carries an
 * equivalent nested `thread` object; both shapes are read so a contract change
 * shows up as a single failing probe rather than a wrong redirect.
 */
export function threadFromLookup(
  payload: unknown,
): { threadId: string; workspaceId: string | null } | null {
  const body = recordOf(payload);
  if (!body) return null;
  const nested = recordOf(body.thread);
  const threadId =
    nonEmptyString(body.thread_id) ??
    nonEmptyString(body.id) ??
    nonEmptyString(nested?.thread_id) ??
    nonEmptyString(nested?.id);
  if (!threadId) return null;
  const workspaceId = nonEmptyString(body.workspace_id) ?? nonEmptyString(nested?.workspace_id);
  return { threadId, workspaceId };
}

/**
 * What the alias probe says. `null` while it has neither answered nor failed;
 * a 2xx that names no thread is treated as unavailable rather than as proof
 * the link is dead, because the request that proves it failed to parse.
 */
export function threadAliasOutcome(payload: unknown, error: unknown): ThreadAliasOutcome | null {
  if (payload !== undefined && payload !== null) {
    const thread = threadFromLookup(payload);
    return thread ? { kind: 'thread', ...thread } : { kind: 'unavailable' };
  }
  if (!error) return null;
  return apiErrorStatus(error) === 404 ? { kind: 'missing' } : { kind: 'unavailable' };
}

/** Where a thread alias belongs, with the state that saves a second lookup. */
export function threadAliasTarget(
  outcome: ThreadAliasOutcome,
): { pathname: string; state: { workspaceId: string | null } } | null {
  if (outcome.kind !== 'thread') return null;
  return {
    pathname: `/chat/t/${outcome.threadId}`,
    state: { workspaceId: outcome.workspaceId },
  };
}
