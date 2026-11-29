/**
 * `ashare.breadth` — the whole A-share market as one temperature gauge.
 *
 * One read of `/ashare/breadth` gives the advance/decline counts, the limit-up
 * and limit-down tallies and the 13-bucket distribution. The bucket bars are
 * drawn from that distribution directly: their heights are relative to the
 * fullest bucket, so the shape of the session survives even when the counts
 * are in the hundreds.
 *
 * @module pages/Dashboard/widgets/definitions/AshareBreadthWidget
 */
import { useTranslation } from 'react-i18next';
import { Gauge } from 'lucide-react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { FeatureOff } from '@/components/FeatureOff';
import { cn } from '@/lib/utils';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useAshareBreadth } from '../../hooks/useAshareDashboard';
import type { AshareBreadth } from '../../utils/ashare';
import {
  AshareAsOf,
  AshareStatePanel,
  ashareViewState,
  moveTone,
} from './_asharePrimitives';

type BreadthConfig = Record<string, never>;

export interface AshareBreadthViewProps {
  breadth: AshareBreadth | null;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  asOf: number | null;
  refetch: () => void;
}

/** A bucket's tone: the first half falls, the middle is flat, the last half rises. */
function bucketTone(index: number, count: number): string {
  if (count === 0) return 'var(--color-bg-subtle)';
  if (index < 6) return 'var(--color-loss)';
  if (index === 6) return 'var(--color-text-tertiary)';
  return 'var(--color-profit)';
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareBreadthView({
  breadth,
  loading,
  error,
  stale,
  asOf,
  refetch,
}: AshareBreadthViewProps) {
  const { t } = useTranslation();
  const state = ashareViewState({ loading, error, count: breadth?.total ?? 0 });

  if (state !== 'ready' || breadth === null) {
    return (
      <div className="h-full">
        <AshareStatePanel
          state={state}
          onRetry={refetch}
          emptyIcon={<Gauge className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
          emptyTitle={t('dashboard.widgets.ashareBreadth.empty')}
          emptyHint={t('dashboard.widgets.ashareBreadth.emptyHint')}
        />
      </div>
    );
  }

  const peak = breadth.distribution.reduce((max, bucket) => Math.max(max, bucket.count), 0);
  const temperature = Math.round(breadth.temperature * 1000) / 10;

  return (
    <div className="h-full flex flex-col gap-2" data-testid="ashare-breadth">
      <div className="flex items-start justify-between gap-3">
        <div className="flex flex-col">
          <span
            className="text-[0.625rem] uppercase tracking-[0.14em]"
            style={{ color: 'var(--color-text-tertiary)' }}
          >
            {t('dashboard.widgets.ashareBreadth.temperature')}
          </span>
          <span
            className="dashboard-mono text-xl leading-tight tabular-nums"
            style={{ color: moveTone(temperature) }}
          >
            {temperature.toFixed(1)}%
          </span>
        </div>
        <div className="flex items-center gap-3">
          <BreadthTally label={t('dashboard.widgets.ashareBreadth.up')} value={breadth.up} tone="var(--color-profit)" />
          <BreadthTally label={t('dashboard.widgets.ashareBreadth.down')} value={breadth.down} tone="var(--color-loss)" />
          <BreadthTally
            label={t('dashboard.widgets.ashareBreadth.flat')}
            value={breadth.flat}
            tone="var(--color-text-tertiary)"
          />
        </div>
      </div>

      <div className="flex items-end gap-1 h-14" data-testid="ashare-breadth-distribution">
        {breadth.distribution.map((bucket, index) => {
          const ratio = peak > 0 ? bucket.count / peak : 0;
          return (
            <div key={bucket.bucket} className="flex-1 flex flex-col items-center gap-1 min-w-0">
              <div
                role="img"
                aria-label={`${bucket.bucket}: ${bucket.count}`}
                title={`${bucket.bucket}: ${bucket.count}`}
                className="w-full rounded-sm transition-[height]"
                style={{
                  height: `${Math.max(2, Math.round(ratio * 44))}px`,
                  backgroundColor: bucketTone(index, bucket.count),
                  opacity: bucket.count === 0 ? 0.35 : 1,
                }}
              />
            </div>
          );
        })}
      </div>

      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <LimitTally
            label={t('dashboard.widgets.ashareBreadth.limitUp')}
            value={breadth.limitUp}
            tone="var(--color-profit)"
          />
          <LimitTally
            label={t('dashboard.widgets.ashareBreadth.limitDown')}
            value={breadth.limitDown}
            tone="var(--color-loss)"
          />
        </div>
        <AshareAsOf asOf={asOf} stale={stale} />
      </div>
    </div>
  );
}

function BreadthTally({ label, value, tone }: { label: string; value: number; tone: string }) {
  return (
    <div className="flex flex-col items-end">
      <span className="text-[0.625rem] uppercase tracking-[0.14em]" style={{ color: 'var(--color-text-tertiary)' }}>
        {label}
      </span>
      <span className="dashboard-mono text-sm tabular-nums" style={{ color: tone }}>
        {value}
      </span>
    </div>
  );
}

function LimitTally({ label, value, tone }: { label: string; value: number; tone: string }) {
  return (
    <span
      className={cn('inline-flex items-center gap-1 text-[0.6875rem] dashboard-mono tabular-nums')}
      style={{ color: 'var(--color-text-secondary)' }}
    >
      <span>{label}</span>
      <span style={{ color: tone }}>{value}</span>
    </span>
  );
}

function AshareBreadthWidget(_props: WidgetRenderProps<BreadthConfig>) {
  const { t } = useTranslation();
  const marketEnabled = useFeatureEnabled('market');
  const breadth = useAshareBreadth();

  if (!marketEnabled) {
    return <FeatureOff hint={t('dashboard.widgets.ashareBreadth.notEnabled')} />;
  }
  return <AshareBreadthView {...breadth} />;
}

registerWidget<BreadthConfig>({
  type: 'ashare.breadth',
  titleKey: 'dashboard.widgets.ashareBreadth.title',
  descriptionKey: 'dashboard.widgets.ashareBreadth.description',
  category: 'markets',
  icon: Gauge,
  component: AshareBreadthWidget,
  defaultConfig: {},
  defaultSize: { w: 6, h: 10 },
  minSize: { w: 3, h: 7 },
  maxSize: { w: 12, h: 16 },
});

export default AshareBreadthWidget;
