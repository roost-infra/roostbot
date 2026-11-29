/**
 * `ashare.sentiment` — today's limit-up tape as five figures, plus the last 20
 * trading days of the same (ADR 0030 decision 4).
 *
 * The endpoint derives the rates itself (seal rate = sealed / touched,
 * promotion rate, yesterday's limit-ups' premium and losing effect) and states
 * them as fractions. A yesterday-derived figure is `null` until local history
 * holds a yesterday pool; it is printed as `—` with a note, never as a zero,
 * because "no yesterday data" and "yesterday's limit-ups broke even" are
 * different facts.
 *
 * @module pages/Dashboard/widgets/definitions/AshareSentimentWidget
 */
import { useTranslation } from 'react-i18next';
import { Thermometer } from 'lucide-react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { FeatureOff } from '@/components/FeatureOff';
import { useLocale } from '@/hooks/useLocale';
import { DASH, fixed2, formatCalendarDay, formatCalendarMonthDay, integer } from '@/lib/format';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useAshareSentiment } from '../../hooks/useAshareDashboard';
import type { AshareSentiment, AshareSentimentTrendPoint } from '../../utils/ashare';
import {
  AshareAsOf,
  AshareStatePanel,
  ashareViewState,
  moveTone,
} from './_asharePrimitives';

type SentimentConfig = Record<string, never>;

/** How many trading days the trend strip draws (the endpoint keeps 20). */
const TREND_DAYS = 20;

/** A fraction (`0.9085`) as a percent string (`90.85%`); null stays `—`. */
function ratioPercent(value: number | null, locale: string, { signed = false } = {}): string {
  if (value === null || !Number.isFinite(value)) return DASH;
  const text = fixed2(value * 100, locale);
  if (!signed) return `${text}%`;
  return `${value > 0 ? '+' : ''}${text}%`;
}

function KpiCard({
  label,
  value,
  tone,
  testId,
}: {
  label: string;
  value: string;
  tone?: string;
  testId: string;
}) {
  return (
    <div
      className="rounded px-1.5 py-1 min-w-0"
      style={{ backgroundColor: 'var(--color-bg-subtle)' }}
      data-testid={testId}
    >
      <div
        className="text-[0.5625rem] uppercase tracking-[0.14em] truncate"
        style={{ color: 'var(--color-text-tertiary)' }}
      >
        {label}
      </div>
      <div
        className="dashboard-mono text-sm leading-tight tabular-nums truncate"
        style={{ color: tone ?? 'var(--color-text-primary)' }}
      >
        {value}
      </div>
    </div>
  );
}

/** One bar of the trend strip, scaled to the busiest day on screen. */
function TrendBar({ point, peak, locale }: { point: AshareSentimentTrendPoint; peak: number; locale: string }) {
  const value = point.limitUpCount;
  const height = value !== null && peak > 0 ? Math.max(2, Math.round((value / peak) * 36)) : 2;
  return (
    <div
      className="flex-1 rounded-sm min-w-0"
      title={`${formatCalendarMonthDay(point.date, locale)}: ${value === null ? DASH : integer(value, locale)}`}
      style={{
        height: `${height}px`,
        backgroundColor: value === null ? 'var(--color-bg-subtle)' : 'var(--color-profit)',
        opacity: value === null ? 0.35 : 1,
      }}
    />
  );
}

export interface AshareSentimentViewProps {
  sentiment: AshareSentiment | null;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  asOf: number | null;
  refetch: () => void;
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareSentimentView({
  sentiment,
  loading,
  error,
  stale,
  asOf,
  refetch,
}: AshareSentimentViewProps) {
  const { t } = useTranslation();
  const locale = useLocale();
  const state = ashareViewState({ loading, error, count: sentiment === null ? 0 : 1 });

  if (state !== 'ready' || sentiment === null) {
    return (
      <div className="h-full">
        <AshareStatePanel
          state={state}
          onRetry={refetch}
          emptyIcon={<Thermometer className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
          emptyTitle={t('dashboard.widgets.ashareSentiment.empty')}
          emptyHint={t('dashboard.widgets.ashareSentiment.emptyHint')}
        />
      </div>
    );
  }

  const trend = sentiment.trend.slice(-TREND_DAYS);
  const peak = trend.reduce((max, point) => Math.max(max, point.limitUpCount ?? 0), 0);
  // The three figures that need a yesterday pool. Any one missing means local
  // history has no yesterday yet; say so rather than let a `—` be read as zero.
  const yesterdayMissing =
    sentiment.promotionRate === null ||
    sentiment.yesterdayLimitUpPremium === null ||
    sentiment.losingEffect === null;

  return (
    <div className="h-full flex flex-col gap-1.5" data-testid="ashare-sentiment">
      <div className="flex items-center justify-between gap-2">
        <span
          className="text-[0.625rem] dashboard-mono truncate"
          style={{ color: 'var(--color-text-tertiary)' }}
          data-testid="ashare-sentiment-date"
        >
          {sentiment.date
            ? t('dashboard.widgets.ashareSentiment.dataDate', {
                date: formatCalendarDay(sentiment.date, locale),
              })
            : ''}
        </span>
        <AshareAsOf asOf={asOf} stale={stale} />
      </div>

      <div className="grid grid-cols-5 gap-1" data-testid="ashare-sentiment-kpis">
        <KpiCard
          label={t('dashboard.widgets.ashareSentiment.kpi.maxBoards')}
          value={sentiment.maxBoards === null ? DASH : integer(sentiment.maxBoards, locale)}
          testId="ashare-sentiment-max-boards"
        />
        <KpiCard
          label={t('dashboard.widgets.ashareSentiment.kpi.sealRate')}
          value={ratioPercent(sentiment.sealRate, locale)}
          testId="ashare-sentiment-seal-rate"
        />
        <KpiCard
          label={t('dashboard.widgets.ashareSentiment.kpi.promotionRate')}
          value={ratioPercent(sentiment.promotionRate, locale)}
          testId="ashare-sentiment-promotion-rate"
        />
        <KpiCard
          label={t('dashboard.widgets.ashareSentiment.kpi.premium')}
          value={ratioPercent(sentiment.yesterdayLimitUpPremium, locale, { signed: true })}
          tone={moveTone(sentiment.yesterdayLimitUpPremium)}
          testId="ashare-sentiment-premium"
        />
        <KpiCard
          label={t('dashboard.widgets.ashareSentiment.kpi.losingEffect')}
          value={ratioPercent(sentiment.losingEffect, locale)}
          testId="ashare-sentiment-losing-effect"
        />
      </div>

      <div className="flex flex-col gap-1 min-h-0">
        <span className="text-[0.625rem]" style={{ color: 'var(--color-text-tertiary)' }}>
          {t('dashboard.widgets.ashareSentiment.trendLabel', { days: trend.length })}
        </span>
        {trend.length > 0 ? (
          <div
            className="flex items-end gap-0.5 h-10"
            data-testid="ashare-sentiment-trend"
            role="img"
            aria-label={t('dashboard.widgets.ashareSentiment.trendLabel', { days: trend.length })}
          >
            {trend.map((point) => (
              <TrendBar key={point.date} point={point} peak={peak} locale={locale} />
            ))}
          </div>
        ) : (
          <span className="text-[0.625rem]" style={{ color: 'var(--color-text-tertiary)' }}>
            {t('dashboard.widgets.ashareSentiment.trendEmpty')}
          </span>
        )}
      </div>

      {yesterdayMissing ? (
        <p
          className="text-[0.625rem] leading-snug"
          style={{ color: 'var(--color-text-tertiary)' }}
          data-testid="ashare-sentiment-history-hint"
        >
          {t('dashboard.widgets.ashareSentiment.noYesterdayHistory')}
        </p>
      ) : null}
    </div>
  );
}

function AshareSentimentWidget(_props: WidgetRenderProps<SentimentConfig>) {
  const { t } = useTranslation();
  const marketEnabled = useFeatureEnabled('market');
  const sentiment = useAshareSentiment();

  if (!marketEnabled) {
    return <FeatureOff hint={t('dashboard.widgets.ashareSentiment.notEnabled')} />;
  }
  return (
    <AshareSentimentView
      sentiment={sentiment.sentiment}
      loading={sentiment.loading}
      error={sentiment.error}
      stale={sentiment.stale}
      asOf={sentiment.asOf}
      refetch={sentiment.refetch}
    />
  );
}

registerWidget<SentimentConfig>({
  type: 'ashare.sentiment',
  titleKey: 'dashboard.widgets.ashareSentiment.title',
  descriptionKey: 'dashboard.widgets.ashareSentiment.description',
  category: 'markets',
  icon: Thermometer,
  component: AshareSentimentWidget,
  defaultConfig: {},
  defaultSize: { w: 6, h: 13 },
  minSize: { w: 4, h: 9 },
  maxSize: { w: 12, h: 20 },
});

export default AshareSentimentWidget;
