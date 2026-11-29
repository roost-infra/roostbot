/**
 * `ashare.moversBoard` — the A-share movers, one sort field at a time.
 *
 * The tabs are the four fields `/ashare/rank` accepts; each is its own cache
 * entry on the server, so switching tabs is a read of an entry that may
 * already be warm. The table keeps the server's order — re-sorting on the
 * client would disagree with the "as of" time printed beside it.
 *
 * @module pages/Dashboard/widgets/definitions/AshareMoversBoardWidget
 */
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ListOrdered } from 'lucide-react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { FeatureOff } from '@/components/FeatureOff';
import { useLocale } from '@/hooks/useLocale';
import { compactNumber, fixed2, DASH } from '@/lib/format';
import { cn } from '@/lib/utils';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useAshareMovers } from '../../hooks/useAshareDashboard';
import type { AshareRank, AshareRankField } from '../../utils/ashare';
import {
  AshareAsOf,
  AshareStatePanel,
  ashareViewState,
  moveTone,
  signedPercent,
} from './_asharePrimitives';

type MoversConfig = Record<string, never>;

/** The tabs, in the order the API documents the fields. */
const FIELD_TABS: ReadonlyArray<{ field: AshareRankField; labelKey: string }> = [
  { field: 'change', labelKey: 'dashboard.widgets.ashareMoversBoard.fields.change' },
  { field: 'volume_ratio', labelKey: 'dashboard.widgets.ashareMoversBoard.fields.volumeRatio' },
  { field: 'turnover', labelKey: 'dashboard.widgets.ashareMoversBoard.fields.turnover' },
  { field: 'amplitude', labelKey: 'dashboard.widgets.ashareMoversBoard.fields.amplitude' },
];

export interface AshareMoversBoardViewProps {
  rank: AshareRank | null;
  field: AshareRankField;
  onFieldChange: (field: AshareRankField) => void;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  asOf: number | null;
  refetch: () => void;
}

/** The value a row prints under the active tab, so the column matches the sort. */
function fieldFigure(row: AshareRank['items'][number], field: AshareRankField): string {
  switch (field) {
    case 'change':
      return signedPercent(row.changePct);
    case 'volume_ratio':
      return row.volumeRatio === null ? DASH : row.volumeRatio.toFixed(2);
    case 'turnover':
      return row.turnover === null ? DASH : `${row.turnover.toFixed(2)}%`;
    case 'amplitude':
      return row.amplitude === null ? DASH : `${row.amplitude.toFixed(2)}%`;
  }
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareMoversBoardView({
  rank,
  field,
  onFieldChange,
  loading,
  error,
  stale,
  asOf,
  refetch,
}: AshareMoversBoardViewProps) {
  const { t } = useTranslation();
  const locale = useLocale();
  const items = rank?.items ?? [];
  const state = ashareViewState({ loading, error, count: items.length });

  return (
    <div className="h-full flex flex-col gap-1.5" data-testid="ashare-movers-board">
      <div className="flex items-center justify-between gap-2 flex-wrap">
        <div className="flex items-center gap-0.5" role="tablist">
          {FIELD_TABS.map((tab) => {
            const active = tab.field === field;
            return (
              <button
                key={tab.field}
                type="button"
                role="tab"
                aria-selected={active}
                onClick={() => onFieldChange(tab.field)}
                className={cn(
                  'px-1.5 py-0.5 rounded text-[0.6875rem] transition-colors widget-drag-cancel',
                  active ? 'dashboard-mono' : '',
                )}
                style={{
                  color: active ? 'var(--color-text-primary)' : 'var(--color-text-tertiary)',
                  backgroundColor: active ? 'var(--color-bg-subtle)' : 'transparent',
                }}
              >
                {t(tab.labelKey)}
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
          emptyIcon={<ListOrdered className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
          emptyTitle={t('dashboard.widgets.ashareMoversBoard.empty')}
          emptyHint={t('dashboard.widgets.ashareMoversBoard.emptyHint')}
        />
      ) : (
        <div className="dash-scroll">
          <table className="w-full text-[0.6875rem] dashboard-mono tabular-nums">
            <thead>
              <tr style={{ color: 'var(--color-text-tertiary)' }}>
                <th className="text-left font-normal pb-1">{t('dashboard.widgets.ashareMoversBoard.columns.name')}</th>
                <th className="text-right font-normal pb-1">{t('dashboard.widgets.ashareMoversBoard.columns.price')}</th>
                <th className="text-right font-normal pb-1">{t('dashboard.widgets.ashareMoversBoard.columns.change')}</th>
                <th className="text-right font-normal pb-1">{t('dashboard.widgets.ashareMoversBoard.columns.figure')}</th>
              </tr>
            </thead>
            <tbody>
              {items.map((row) => (
                <tr key={row.symbol} title={row.symbol}>
                  <td className="text-left py-0.5 max-w-28 truncate" style={{ color: 'var(--color-text-primary)' }}>
                    {row.name}
                  </td>
                  <td className="text-right py-0.5" style={{ color: 'var(--color-text-primary)' }}>
                    {row.price === null ? DASH : fixed2(row.price, locale)}
                  </td>
                  <td className="text-right py-0.5" style={{ color: moveTone(row.changePct) }}>
                    {signedPercent(row.changePct)}
                  </td>
                  <td className="text-right py-0.5" style={{ color: 'var(--color-text-secondary)' }}>
                    {fieldFigure(row, field)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      {state === 'ready' && rank ? (
        <div
          className="text-[0.625rem] dashboard-mono tabular-nums"
          style={{ color: 'var(--color-text-tertiary)' }}
        >
          {t('dashboard.widgets.ashareMoversBoard.summary', {
            stocks: items.length,
            amount: compactNumber(
              items.reduce((sum, row) => sum + (row.amount ?? 0), 0),
              locale,
            ),
          })}
        </div>
      ) : null}
    </div>
  );
}

function AshareMoversBoardWidget(_props: WidgetRenderProps<MoversConfig>) {
  const { t } = useTranslation();
  const marketEnabled = useFeatureEnabled('market');
  const [field, setField] = useState<AshareRankField>('change');
  const movers = useAshareMovers(field, 'desc', 20);

  if (!marketEnabled) {
    return <FeatureOff hint={t('dashboard.widgets.ashareMoversBoard.notEnabled')} />;
  }
  return (
    <AshareMoversBoardView
      rank={movers.rank}
      field={field}
      onFieldChange={setField}
      loading={movers.loading}
      error={movers.error}
      stale={movers.stale}
      asOf={movers.asOf}
      refetch={movers.refetch}
    />
  );
}

registerWidget<MoversConfig>({
  type: 'ashare.moversBoard',
  titleKey: 'dashboard.widgets.ashareMoversBoard.title',
  descriptionKey: 'dashboard.widgets.ashareMoversBoard.description',
  category: 'markets',
  icon: ListOrdered,
  component: AshareMoversBoardWidget,
  defaultConfig: {},
  defaultSize: { w: 6, h: 16 },
  minSize: { w: 4, h: 10 },
  maxSize: { w: 12, h: 28 },
});

export default AshareMoversBoardWidget;
