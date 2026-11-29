/**
 * The pieces the four batch-1 A-share widgets share: the four-state panel
 * (loading / empty / error / stale) and the data-time line.
 *
 * ADR 0019 requires all four states of every A-share widget, and one
 * implementation is what keeps them saying the same thing: a failed read is
 * never a blank card, and a stale one still prints the timestamp of what is on
 * screen.
 *
 * @module pages/Dashboard/widgets/definitions/_asharePrimitives
 */
import type { ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { AlertTriangle, RotateCw } from 'lucide-react';
import { clockTime } from '@/lib/format';
import { useLocale } from '@/hooks/useLocale';
import { cn } from '@/lib/utils';

export type AshareViewState = 'loading' | 'error' | 'empty' | 'ready';

/**
 * Which of the four states a widget is in.
 *
 * `error` is only the first-load failure: once anything has landed, a failed
 * refresh is `ready` plus the stale banner (`stale` from the hook), so a
 * dip in the network never replaces the content the reader is looking at.
 */
export function ashareViewState({
  loading,
  error,
  count,
}: {
  loading: boolean;
  error: Error | null;
  count: number;
}): AshareViewState {
  if (count > 0) return 'ready';
  if (loading) return 'loading';
  if (error) return 'error';
  return 'empty';
}

const SKELETON_ROWS = 4;

function LoadingRows() {
  return (
    <div className="space-y-1.5 py-1" data-testid="ashare-loading">
      {Array.from({ length: SKELETON_ROWS }).map((_, i) => (
        <div
          key={i}
          className="h-7 rounded animate-pulse"
          style={{ backgroundColor: 'var(--color-bg-subtle)', opacity: 1 - i * 0.1 }}
        />
      ))}
    </div>
  );
}

/**
 * The three states a widget draws instead of its content. `ready` renders
 * nothing here — the widget draws its own body.
 */
export function AshareStatePanel({
  state,
  onRetry,
  emptyIcon,
  emptyTitle,
  emptyHint,
  emptyAction,
}: {
  state: AshareViewState;
  onRetry: () => void;
  emptyIcon?: ReactNode;
  emptyTitle?: string;
  emptyHint?: string;
  emptyAction?: ReactNode;
}) {
  const { t } = useTranslation();

  if (state === 'ready') return null;
  if (state === 'loading') return <LoadingRows />;

  if (state === 'error') {
    return (
      <div
        className="h-full min-h-24 flex flex-col items-center justify-center gap-2 px-4 py-6 text-center"
        data-testid="ashare-error"
        role="alert"
      >
        <AlertTriangle className="h-4 w-4" style={{ color: 'var(--color-warning)' }} />
        <p className="text-xs" style={{ color: 'var(--color-text-secondary)' }}>
          {t('dashboard.widgets.ashareShared.error')}
        </p>
        <button
          type="button"
          onClick={onRetry}
          className="dash-link flex items-center gap-1 text-[0.6875rem] widget-drag-cancel"
        >
          <RotateCw className="h-3 w-3" />
          {t('dashboard.widgets.ashareShared.retry')}
        </button>
      </div>
    );
  }

  return (
    <div
      className="h-full min-h-24 flex flex-col items-center justify-center gap-3 px-4 py-6 text-center"
      data-testid="ashare-empty"
    >
      {emptyIcon ? (
        <div
          className="h-9 w-9 rounded-full flex items-center justify-center"
          style={{ backgroundColor: 'var(--color-bg-subtle)' }}
        >
          {emptyIcon}
        </div>
      ) : null}
      <div>
        <div className="dashboard-mono text-sm mb-0.5" style={{ color: 'var(--color-text-primary)' }}>
          {emptyTitle ?? t('dashboard.widgets.ashareShared.empty')}
        </div>
        {emptyHint ? (
          <div className="text-[0.6875rem]" style={{ color: 'var(--color-text-tertiary)' }}>
            {emptyHint}
          </div>
        ) : null}
      </div>
      {emptyAction}
    </div>
  );
}

/**
 * The data-time line: when the figures on screen were printed, and — when the
 * hook says so — that they are the last known ones rather than a live read.
 *
 * Always rendered for a widget that has content, so the stale case never
 * appears as a silent substitution: the timestamp is the evidence.
 */
export function AshareAsOf({
  asOf,
  stale,
  className,
}: {
  /** Print time (Unix ms), or RFC 3339 text from an endpoint that stamps it so. */
  asOf: number | string | null;
  stale: boolean;
  className?: string;
}) {
  const { t } = useTranslation();
  const locale = useLocale();
  if (asOf === null || asOf === '') return null;
  const date = new Date(asOf);
  if (Number.isNaN(date.getTime())) return null;
  const time = clockTime(date, locale);
  return (
    <span
      className={cn('inline-flex items-center gap-1.5 text-[0.625rem] dashboard-mono', className)}
      style={{ color: 'var(--color-text-tertiary)' }}
      title={date.toISOString()}
      data-testid="ashare-as-of"
      data-stale={stale ? '' : undefined}
    >
      {stale ? (
        <span
          className="uppercase tracking-[0.14em]"
          style={{ color: 'var(--color-text-secondary)' }}
        >
          {t('dashboard.widgets.ashareShared.stale')}
        </span>
      ) : null}
      <span>{t('dashboard.widgets.ashareShared.asOf', { time })}</span>
    </span>
  );
}

/** A percent move with its sign, `+2.31%`, for figures a tile prints inline. */
export function signedPercent(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value)) return '—';
  const sign = value > 0 ? '+' : '';
  return `${sign}${value.toFixed(2)}%`;
}

/** The tone a move is said in: profit for up, loss for down, muted for flat. */
export function moveTone(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value) || value === 0) {
    return 'var(--color-text-tertiary)';
  }
  return value > 0 ? 'var(--color-profit)' : 'var(--color-loss)';
}
