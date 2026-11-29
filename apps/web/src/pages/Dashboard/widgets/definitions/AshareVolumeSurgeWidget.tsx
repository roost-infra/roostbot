/**
 * `ashare.volumeSurge` — who is trading heavier than their own recent average.
 *
 * `ratio` is today's volume over the trailing average; a reading of 2.0 means
 * twice the usual turnover. The window is the reader's choice (3 / 5 / 10
 * trading days) and each window is its own cached answer on the server.
 *
 * @module pages/Dashboard/widgets/definitions/AshareVolumeSurgeWidget
 */
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Activity } from 'lucide-react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { FeatureOff } from '@/components/FeatureOff';
import { useLocale } from '@/hooks/useLocale';
import { compactNumber, fixed2, DASH } from '@/lib/format';
import { cn } from '@/lib/utils';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useAshareVolumeSurge } from '../../hooks/useAshareDashboard';
import type { AshareVolumeSurge } from '../../utils/ashare';
import {
  AshareAsOf,
  AshareStatePanel,
  ashareViewState,
  moveTone,
  signedPercent,
} from './_asharePrimitives';

/** Config: the look-back a fresh widget opens on. */
interface SurgeConfig {
  days?: number;
}

/** The look-back windows the widget offers. */
const DAY_OPTIONS = [3, 5, 10] as const;
const DEFAULT_DAYS = 5;

export interface AshareVolumeSurgeViewProps {
  surge: AshareVolumeSurge | null;
  days: number;
  onDaysChange: (days: number) => void;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  asOf: number | null;
  refetch: () => void;
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareVolumeSurgeView({
  surge,
  days,
  onDaysChange,
  loading,
  error,
  stale,
  asOf,
  refetch,
}: AshareVolumeSurgeViewProps) {
  const { t } = useTranslation();
  const locale = useLocale();
  const items = surge?.items ?? [];
  const state = ashareViewState({ loading, error, count: items.length });

  return (
    <div className="h-full flex flex-col gap-1.5" data-testid="ashare-volume-surge">
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-0.5">
          {DAY_OPTIONS.map((option) => {
            const active = option === days;
            return (
              <button
                key={option}
                type="button"
                onClick={() => onDaysChange(option)}
                aria-pressed={active}
                className={cn('px-1.5 py-0.5 rounded text-[0.6875rem] widget-drag-cancel')}
                style={{
                  color: active ? 'var(--color-text-primary)' : 'var(--color-text-tertiary)',
                  backgroundColor: active ? 'var(--color-bg-subtle)' : 'transparent',
                }}
              >
                {t('dashboard.widgets.ashareVolumeSurge.days', { days: option })}
              </button>
            );
          })}
        </div>
        <AshareAsOf asOf={asOf} stale={stale} />
      </div>

      {state !== 'ready' ? (
        <AshareStatePanel
          state={state}
          onRetry={refetch}
          emptyIcon={<Activity className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
          emptyTitle={t('dashboard.widgets.ashareVolumeSurge.empty')}
          emptyHint={t('dashboard.widgets.ashareVolumeSurge.emptyHint')}
        />
      ) : (
        <div className="dash-scroll">
          <table className="w-full text-[0.6875rem] dashboard-mono tabular-nums">
            <thead>
              <tr style={{ color: 'var(--color-text-tertiary)' }}>
                <th className="text-left font-normal pb-1">{t('dashboard.widgets.ashareVolumeSurge.columns.name')}</th>
                <th className="text-right font-normal pb-1">{t('dashboard.widgets.ashareVolumeSurge.columns.ratio')}</th>
                <th className="text-right font-normal pb-1">{t('dashboard.widgets.ashareVolumeSurge.columns.amount')}</th>
                <th className="text-right font-normal pb-1">{t('dashboard.widgets.ashareVolumeSurge.columns.change')}</th>
              </tr>
            </thead>
            <tbody>
              {items.map((row) => (
                <tr key={row.symbol} title={row.symbol}>
                  <td className="text-left py-0.5 max-w-28 truncate" style={{ color: 'var(--color-text-primary)' }}>
                    {row.name}
                  </td>
                  <td
                    className="text-right py-0.5"
                    style={{
                      color:
                        row.ratio !== null && row.ratio >= 1.5
                          ? 'var(--color-profit)'
                          : 'var(--color-text-primary)',
                    }}
                  >
                    {row.ratio === null ? DASH : `${fixed2(row.ratio, locale)}×`}
                  </td>
                  <td className="text-right py-0.5" style={{ color: 'var(--color-text-secondary)' }}>
                    {row.amount === null ? DASH : compactNumber(row.amount, locale)}
                  </td>
                  <td className="text-right py-0.5" style={{ color: moveTone(row.changePct) }}>
                    {signedPercent(row.changePct)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}

function AshareVolumeSurgeWidget({ instance }: WidgetRenderProps<SurgeConfig>) {
  const { t } = useTranslation();
  const marketEnabled = useFeatureEnabled('market');
  const [days, setDays] = useState<number>(() => {
    const configured = instance.config?.days;
    return typeof configured === 'number' && configured > 0 ? configured : DEFAULT_DAYS;
  });
  const surge = useAshareVolumeSurge(days, 20);

  if (!marketEnabled) {
    return <FeatureOff hint={t('dashboard.widgets.ashareVolumeSurge.notEnabled')} />;
  }
  return (
    <AshareVolumeSurgeView
      surge={surge.surge}
      days={days}
      onDaysChange={setDays}
      loading={surge.loading}
      error={surge.error}
      stale={surge.stale}
      asOf={surge.asOf}
      refetch={surge.refetch}
    />
  );
}

registerWidget<SurgeConfig>({
  type: 'ashare.volumeSurge',
  titleKey: 'dashboard.widgets.ashareVolumeSurge.title',
  descriptionKey: 'dashboard.widgets.ashareVolumeSurge.description',
  category: 'markets',
  icon: Activity,
  component: AshareVolumeSurgeWidget,
  defaultConfig: {},
  defaultSize: { w: 6, h: 16 },
  minSize: { w: 4, h: 10 },
  maxSize: { w: 12, h: 26 },
});

export default AshareVolumeSurgeWidget;
