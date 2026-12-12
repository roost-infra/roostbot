/**
 * Persisted history (`GET /threads/{id}`) overlaid with the live event stream.
 *
 * The newest page is a query. Earlier pages accumulate in state, and a turn
 * that just settled bumps the query so the stored snapshot replaces the live
 * one. Neither path invents a clock.
 */
import { keepPreviousData, useQuery } from '@tanstack/react-query';
import { useCallback, useMemo, useState, useSyncExternalStore } from 'react';
import type { RoostbotItem } from '@/lib/roostbot/frames';
import { queryKeys } from '@/lib/queryKeys';
import { fetchThreadHistory, type ThreadHistoryPage } from '../utils/api/messages';
import { readLiveSource, subscribeLiveSource } from './liveBus';
import { emptySource, overlayItems, unionItems } from './source';

const PAGE = 200;
const EMPTY = emptySource();
const EMPTY_PAGE: ThreadHistoryPage = { items: [], next_cursor: null, prev_cursor: null };

export function useTrajectory(threadId: string | null | undefined, running: boolean) {
  const enabled = !!threadId && threadId !== '__default__';
  const [generation, setGeneration] = useState(0);
  const [seenRunning, setSeenRunning] = useState(running);
  if (running !== seenRunning) {
    setSeenRunning(running);
    if (seenRunning && !running) setGeneration((n) => n + 1);
  }

  const newest = useQuery({
    queryKey: queryKeys.threads.trajectory(threadId ?? '', generation),
    enabled,
    placeholderData: keepPreviousData,
    queryFn: async ({ signal }) => {
      try {
        return await fetchThreadHistory(threadId ?? '', { limit: PAGE, signal });
      } catch (error) {
        const message = error instanceof Error ? error.message : '';
        if (message.includes('404')) return EMPTY_PAGE;
        throw error;
      }
    },
  });

  const [older, setOlder] = useState<{ threadId: string; items: RoostbotItem[]; cursor: number | null } | null>(null);
  const [olderPhase, setOlderPhase] = useState<'idle' | 'loading'>('idle');
  const olderForThis = older?.threadId === threadId ? older : null;

  const live = useSyncExternalStore(
    (onChange) => subscribeLiveSource((id) => {
      if (id === threadId) onChange();
    }),
    () => (threadId ? readLiveSource(threadId) : EMPTY),
    () => EMPTY,
  );

  const loadEarlier = useCallback(() => {
    if (!enabled || !threadId || olderPhase === 'loading') return;
    const cursor = olderForThis ? olderForThis.cursor : newest.data?.prev_cursor;
    if (typeof cursor !== 'number') return;
    setOlderPhase('loading');
    fetchThreadHistory(threadId, { limit: PAGE, before: cursor }).then((page) => {
      setOlder((prev) => ({
        threadId,
        items: unionItems(page.items, prev?.threadId === threadId ? prev.items : []),
        cursor: typeof page.prev_cursor === 'number' ? page.prev_cursor : null,
      }));
      setOlderPhase('idle');
    }).catch(() => {
      setOlderPhase('idle');
    });
  }, [enabled, threadId, olderPhase, olderForThis, newest.data?.prev_cursor]);

  const history = useMemo(
    () => unionItems(olderForThis?.items ?? [], newest.data?.items ?? []),
    [olderForThis, newest.data],
  );
  const items = useMemo(
    () => (enabled ? overlayItems(history, live) : []),
    [enabled, history, live],
  );
  const olderCursor = olderForThis
    ? olderForThis.cursor
    : (typeof newest.data?.prev_cursor === 'number' ? newest.data.prev_cursor : null);
  const phase: 'idle' | 'loading' | 'ready' | 'error' = !enabled
    ? 'idle'
    : newest.isError
      ? 'error'
      : newest.isPending
        ? 'loading'
        : 'ready';

  return { items, turnUsage: live.turnUsage, phase, olderCursor, olderPhase, loadEarlier };
}
