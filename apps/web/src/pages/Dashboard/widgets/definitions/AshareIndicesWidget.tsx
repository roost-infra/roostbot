/**
 * `ashare.indices` — the A-share tape: the five broad gauges as one strip.
 *
 * The row is the CN index catalog, not the dashboard's current region: this
 * widget belongs to the A-share preset, so it keeps saying A-share even when
 * the reader has switched the rest of the page to US.
 *
 * @module pages/Dashboard/widgets/definitions/AshareIndicesWidget
 */
import { useTranslation } from 'react-i18next';
import { LineChart } from 'lucide-react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { FeatureOff } from '@/components/FeatureOff';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useAshareIndices } from '../../hooks/useAshareDashboard';
import type { AshareIndexTile } from '../../hooks/useAshareDashboard';
import {
  AshareAsOf,
  AshareStatePanel,
  ashareViewState,
  moveTone,
  signedPercent,
} from './_asharePrimitives';

type IndicesConfig = Record<string, never>;

export interface AshareIndicesViewProps {
  tiles: AshareIndexTile[];
  loading: boolean;
  error: Error | null;
  stale: boolean;
  asOf: number | null;
  refetch: () => void;
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareIndicesView({
  tiles,
  loading,
  error,
  stale,
  asOf,
  refetch,
}: AshareIndicesViewProps) {
  const { t } = useTranslation();
  // A tile with no price is not content: five blanks read as a broken board,
  // so the panel says "no quotes" instead of drawing them.
  const priced = tiles.filter((tile) => tile.price !== null);
  const state = ashareViewState({ loading, error, count: priced.length });

  if (state !== 'ready') {
    return (
      <div className="h-full">
        <AshareStatePanel
          state={state}
          onRetry={refetch}
          emptyIcon={<LineChart className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
          emptyTitle={t('dashboard.widgets.ashareIndices.empty')}
          emptyHint={t('dashboard.widgets.ashareIndices.emptyHint')}
        />
      </div>
    );
  }

  return (
    <div className="h-full flex flex-col justify-between gap-2" data-testid="ashare-indices">
      <div className="flex flex-wrap items-stretch gap-x-4 gap-y-2">
        {tiles.map((tile) => (
          <div key={tile.symbol} className="min-w-24 flex-1 flex flex-col gap-0.5">
            <span
              className="text-[0.625rem] uppercase tracking-[0.14em] truncate"
              style={{ color: 'var(--color-text-tertiary)' }}
              title={tile.symbol}
            >
              {tile.name}
            </span>
            <span
              className="dashboard-mono text-[0.9375rem] leading-tight tabular-nums truncate"
              style={{ color: 'var(--color-text-primary)' }}
            >
              {tile.price === null ? '—' : tile.price.toFixed(2)}
            </span>
            <span
              className="dashboard-mono text-[0.6875rem] tabular-nums"
              style={{ color: moveTone(tile.changePercent) }}
            >
              {signedPercent(tile.changePercent)}
            </span>
          </div>
        ))}
      </div>
      <AshareAsOf asOf={asOf} stale={stale} />
    </div>
  );
}

function AshareIndicesWidget(_props: WidgetRenderProps<IndicesConfig>) {
  const { t } = useTranslation();
  const marketEnabled = useFeatureEnabled('market');
  const indices = useAshareIndices();

  if (!marketEnabled) {
    return <FeatureOff hint={t('dashboard.widgets.ashareIndices.notEnabled')} />;
  }
  return <AshareIndicesView {...indices} />;
}

registerWidget<IndicesConfig>({
  type: 'ashare.indices',
  titleKey: 'dashboard.widgets.ashareIndices.title',
  descriptionKey: 'dashboard.widgets.ashareIndices.description',
  category: 'markets',
  icon: LineChart,
  component: AshareIndicesWidget,
  defaultConfig: {},
  defaultSize: { w: 12, h: 5 },
  minSize: { w: 4, h: 4 },
  maxSize: { w: 12, h: 8 },
  singleton: true,
});

export default AshareIndicesWidget;
