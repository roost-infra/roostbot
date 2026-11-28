// @vitest-environment node
/**
 * The decision behind `/chat/:workspaceId`: when a workspace lookup 404s, a
 * thread id in that slot is corrected to `/chat/t/{id}`; an id that names
 * neither is missing. The route test exercises this through ChatAgent; these
 * pin the shapes the threads API actually answers with.
 */
import { describe, it, expect } from 'vitest';
import {
  threadAliasOutcome,
  threadAliasTarget,
  threadFromLookup,
} from '../threadAlias';

const THREAD = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa';
const WORKSPACE = '11111111-1111-4111-8111-111111111111';

const notFound = () => Object.assign(new Error('not found'), { response: { status: 404 } });
const serverError = () => Object.assign(new Error('boom'), { response: { status: 500 } });

describe('threadFromLookup', () => {
  it('reads the flat body the threads route answers with', () => {
    expect(threadFromLookup({ thread_id: THREAD, workspace_id: WORKSPACE, id: THREAD })).toEqual({
      threadId: THREAD,
      workspaceId: WORKSPACE,
    });
  });

  it('reads a nested thread object as well', () => {
    expect(threadFromLookup({ thread: { id: THREAD, workspace_id: WORKSPACE } })).toEqual({
      threadId: THREAD,
      workspaceId: WORKSPACE,
    });
  });

  it('refuses a body that names no thread', () => {
    expect(threadFromLookup({ items: [] })).toBeNull();
    expect(threadFromLookup(null)).toBeNull();
  });
});

describe('threadAliasOutcome', () => {
  it('is still pending while the probe has neither answered nor failed', () => {
    expect(threadAliasOutcome(undefined, undefined)).toBeNull();
  });

  it('names the thread and its workspace on 200', () => {
    expect(threadAliasOutcome({ thread_id: THREAD, workspace_id: WORKSPACE }, null)).toEqual({
      kind: 'thread',
      threadId: THREAD,
      workspaceId: WORKSPACE,
    });
  });

  it('is missing on 404', () => {
    expect(threadAliasOutcome(undefined, notFound())).toEqual({ kind: 'missing' });
  });

  it('is unavailable on a failure that says nothing about existence', () => {
    expect(threadAliasOutcome(undefined, serverError())).toEqual({ kind: 'unavailable' });
  });

  it('is unavailable when a 2xx names no thread', () => {
    expect(threadAliasOutcome({ items: [] }, null)).toEqual({ kind: 'unavailable' });
  });
});

describe('threadAliasTarget', () => {
  it('corrects a thread id to /chat/t/{id}, carrying the workspace', () => {
    expect(
      threadAliasTarget({ kind: 'thread', threadId: THREAD, workspaceId: WORKSPACE }),
    ).toEqual({
      pathname: `/chat/t/${THREAD}`,
      state: { workspaceId: WORKSPACE },
    });
  });

  it('has no target for an id that names nothing', () => {
    expect(threadAliasTarget({ kind: 'missing' })).toBeNull();
    expect(threadAliasTarget({ kind: 'unavailable' })).toBeNull();
  });
});
