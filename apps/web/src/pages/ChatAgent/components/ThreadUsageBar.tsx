/**
 * The composer's usage status line (issue #39):
 *
 *   459 轮 4581 步 · 211 tok/s   |   2000M tok · 缓存命中 99.6%   |   55%
 *
 * Sits above the input, muted and small. Hover (or the narrow-screen icon)
 * opens the breakdown. Reads `GET /threads/{id}/usage` once when the thread
 * is opened and again when this view's own turn settles — it is not polled.
 */
import { useEffect, useRef, useSyncExternalStore } from 'react';
import { useTranslation } from 'react-i18next';
import { useQuery } from '@tanstack/react-query';
import { Gauge } from 'lucide-react';

import {
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from '@/components/ui/tooltip';
import type { ThreadUsage } from '@/types/api';

import { threadUsageQuery } from '../utils/threadQueries';
import {
  formatPercent,
  formatTokens,
  formatTokensPerSec,
  totalTokens,
} from '../utils/threadUsageFormat';

/** The line is meaningless with no turns, no steps and no tokens: hide it. */
export function hasUsageData(usage: ThreadUsage | null | undefined): usage is ThreadUsage {
  if (!usage) return false;
  return usage.turns > 0 || usage.steps > 0 || totalTokens(usage) > 0;
}

const NARROW_QUERY = '(max-width: 639px)';
const narrowMql = typeof window !== 'undefined' ? window.matchMedia(NARROW_QUERY) : null;

function subscribeNarrow(callback: () => void): () => void {
  if (!narrowMql) return () => {};
  narrowMql.addEventListener('change', callback);
  return () => narrowMql.removeEventListener('change', callback);
}

function getNarrowSnapshot(): boolean {
  return narrowMql?.matches ?? false;
}

function getNarrowServerSnapshot(): boolean {
  return false;
}

/** `true` below 640px: the line folds to an icon with the same breakdown. */
export function useNarrowComposer(): boolean {
  return useSyncExternalStore(subscribeNarrow, getNarrowSnapshot, getNarrowServerSnapshot);
}

/**
 * Data + refresh policy. Three triggers after the first read:
 * - the bar's own turn settles (the stream's `isLoading` flips false);
 * - the view becomes the visible one again (ChatViews are cached, not
 *   unmounted, so a thread switch back is not a remount);
 * - one delayed read after a settle, which reconciles the small window where
 *   the UI sees the terminal frame before spawn_run persisted `runs.usage`.
 * No interval anywhere.
 */
export function ThreadUsageBar({
  threadId,
  isRunning = false,
  isActive = true,
}: {
  threadId: string | null | undefined;
  isRunning?: boolean;
  isActive?: boolean;
}) {
  const query = useQuery(threadUsageQuery(threadId));
  const { refetch } = query;
  const narrow = useNarrowComposer();
  const wasRunning = useRef(isRunning);
  const wasActive = useRef(isActive);

  useEffect(() => {
    const settled = wasRunning.current && !isRunning;
    wasRunning.current = isRunning;
    if (!settled) return;
    void refetch();
    // The server writes the run's usage right after the terminal frame; a
    // single follow-up read closes that race. Not an interval.
    const timer = setTimeout(() => void refetch(), 600);
    return () => clearTimeout(timer);
  }, [isRunning, refetch]);

  useEffect(() => {
    const activated = !wasActive.current && isActive;
    wasActive.current = isActive;
    if (activated) void refetch();
  }, [isActive, refetch]);

  return <ThreadUsageBarView usage={query.data ?? null} narrow={narrow} />;
}

/** The breakdown behind the hover / the narrow-screen icon. */
function UsageDetails({ usage }: { usage: ThreadUsage }) {
  const { t } = useTranslation();
  const hit = formatPercent(usage.cache_hit_ratio);
  const tps = formatTokensPerSec(usage.tokens_per_sec);
  const rows: Array<{ label: string; value: string }> = [];
  if (usage.model) {
    rows.push({ label: t('chat.usageBar.details.model'), value: usage.model });
  }
  rows.push(
    { label: t('chat.usageBar.details.input'), value: formatTokens(usage.input_tokens) },
    { label: t('chat.usageBar.details.output'), value: formatTokens(usage.output_tokens) },
    { label: t('chat.usageBar.details.cacheRead'), value: formatTokens(usage.cache_read_tokens) },
    { label: t('chat.usageBar.details.cacheWrite'), value: formatTokens(usage.cache_write_tokens) },
  );
  if (hit != null) {
    rows.push({ label: t('chat.usageBar.details.cacheHit'), value: `${hit}%` });
  }
  if (tps != null) {
    rows.push({ label: t('chat.usageBar.details.tokensPerSec'), value: `${tps} tok/s` });
  }
  rows.push({
    label: t('chat.usageBar.details.context'),
    value: `${formatTokens(usage.context_used_tokens)} / ${formatTokens(usage.context_window)}`,
  });
  return (
    <dl className="grid grid-cols-[auto_auto] gap-x-3 gap-y-0.5 text-xs">
      {rows.map((row) => (
        <div key={row.label} className="contents">
          <dt style={{ color: 'var(--color-text-tertiary)' }}>{row.label}</dt>
          <dd className="tabular-nums text-right">{row.value}</dd>
        </div>
      ))}
    </dl>
  );
}

/**
 * Pure view, so tests can drive the three states (data / none / narrow)
 * without a QueryClient or a real `matchMedia`.
 */
export function ThreadUsageBarView({
  usage,
  narrow,
}: {
  usage: ThreadUsage | null;
  narrow: boolean;
}) {
  const { t } = useTranslation();
  if (!hasUsageData(usage)) return null;

  const tps = formatTokensPerSec(usage.tokens_per_sec);
  const hit = formatPercent(usage.cache_hit_ratio);
  const pct = formatPercent(usage.context_used_pct);
  const tokens = formatTokens(totalTokens(usage));

  if (narrow) {
    return (
      <div className="flex justify-center py-0.5">
        <TooltipProvider delayDuration={200}>
          <Tooltip>
            <TooltipTrigger asChild>
              <span
                role="img"
                aria-label={t('chat.usageBar.title')}
                className="inline-flex h-6 w-8 shrink-0 cursor-help items-center justify-center text-(--color-text-tertiary) hover:text-(--color-text-secondary)"
              >
                <Gauge className="h-3.5 w-3.5" aria-hidden="true" />
              </span>
            </TooltipTrigger>
            <TooltipContent side="top" align="center">
              <UsageDetails usage={usage} />
            </TooltipContent>
          </Tooltip>
        </TooltipProvider>
      </div>
    );
  }

  return (
    <div className="flex justify-center">
      <TooltipProvider delayDuration={200}>
        <Tooltip>
          <TooltipTrigger asChild>
            <div
              tabIndex={0}
              className="flex flex-wrap items-center justify-center gap-x-2 gap-y-0.5 rounded-sm px-1 text-[11px] leading-4 tabular-nums text-(--color-text-tertiary) select-none hover:text-(--color-text-secondary) focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-hidden"
            >
              <span className="whitespace-nowrap">
                {t('chat.usageBar.turns', { turns: usage.turns })}{' '}
                {t('chat.usageBar.steps', { steps: usage.steps })}
                {tps != null ? ` · ${t('chat.usageBar.tokPerSec', { tps })}` : ''}
              </span>
              <span aria-hidden="true" className="opacity-40">
                |
              </span>
              <span className="whitespace-nowrap">
                {t('chat.usageBar.tokens', { tokens })}
                {hit != null ? ` · ${t('chat.usageBar.cacheHit', { hit })}` : ''}
              </span>
              {pct != null && (
                <>
                  <span aria-hidden="true" className="opacity-40">
                    |
                  </span>
                  <span className="whitespace-nowrap">
                    {t('chat.usageBar.context', { pct })}
                  </span>
                </>
              )}
            </div>
          </TooltipTrigger>
          <TooltipContent side="top" align="center">
            <UsageDetails usage={usage} />
          </TooltipContent>
        </Tooltip>
      </TooltipProvider>
    </div>
  );
}
