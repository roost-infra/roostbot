import { apiErrorStatus } from '@/api/errors';

/** What a failed `/chat/t/:threadId` lookup means for the route. */
export type ThreadRouteFailure = 'not-found' | 'unavailable';

/**
 * The state a failed thread lookup puts the route in, or null when the route
 * should keep rendering what it has.
 *
 * `needsThreadLookup` is the load-bearing term. ChatAgent's lookup query is
 * disabled whenever the workspace id is already known (URL state, a cached
 * view), and a disabled query can hold an error this route never asked for;
 * acting on that error bounced every push into /chat/* back to the gallery.
 *
 * A 404 never evicts the user: the URL stays, the missing-state page explains
 * it, and Back still reaches whatever they came from. `__default__` never
 * reaches here (it is a new-thread entry, not a lookup). A 403 keeps the route
 * so the access-denied surface can render. Any other failure is retryable
 * rather than a reason to silently replace the entry with the gallery.
 */
export function threadRouteFailure(
  needsThreadLookup: boolean,
  threadError: unknown,
  accessDenied: boolean,
  threadResolved: boolean,
): ThreadRouteFailure | null {
  if (!needsThreadLookup || !threadError || accessDenied) return null;
  if (apiErrorStatus(threadError) === 404) return 'not-found';
  // A refetch of a thread already read that merely blinks says nothing about
  // the thread the user is in.
  return threadResolved ? null : 'unavailable';
}
