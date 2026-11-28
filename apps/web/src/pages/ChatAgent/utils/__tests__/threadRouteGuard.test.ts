// @vitest-environment node
/**
 * The gate on ChatAgent's `/chat/t/:threadId` failure state.
 *
 * Regression: a disabled `threads.detail` query can hold an error this route
 * never asked for — the lookup only runs when the workspace id can't be read
 * off the URL or the navigation state. Reading that error ungated turned every
 * push into /chat/* into a bounce back to the workspace gallery.
 *
 * A 404 now renders the missing-state page instead of replacing the URL: the
 * entry the user arrived through stays in history, and Back keeps working.
 */
import { describe, it, expect } from 'vitest';
import { threadRouteFailure } from '../threadRouteGuard';

const notFound = () => Object.assign(new Error('not found'), { response: { status: 404 } });
const forbidden = () => Object.assign(new Error('forbidden'), { response: { status: 403 } });
const unavailable = () => Object.assign(new Error('Network Error'), { response: undefined });

describe('threadRouteFailure', () => {
  it('ignores an error parked on a lookup this route never requested', () => {
    expect(threadRouteFailure(false, notFound(), false, false)).toBeNull();
  });

  it('reports a 404 as not-found instead of leaving the route', () => {
    expect(threadRouteFailure(true, notFound(), false, false)).toBe('not-found');
  });

  it('treats a 404 on a thread already read as gone, not as a blip', () => {
    expect(threadRouteFailure(true, notFound(), false, true)).toBe('not-found');
  });

  it('stays put on 403 so the access-denied surface can render', () => {
    expect(threadRouteFailure(true, forbidden(), true, false)).toBeNull();
  });

  it('stays put when the lookup succeeded', () => {
    expect(threadRouteFailure(true, null, false, true)).toBeNull();
  });

  it('calls a non-404 failure on an unread thread retryable', () => {
    expect(threadRouteFailure(true, unavailable(), false, false)).toBe('unavailable');
  });

  it('ignores a refetch blip on a thread already read', () => {
    expect(threadRouteFailure(true, unavailable(), false, true)).toBeNull();
  });
});
