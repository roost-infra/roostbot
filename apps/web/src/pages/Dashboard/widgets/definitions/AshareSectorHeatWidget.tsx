/**
 * `ashare.sectorHeat` — industry / concept sectors as a red-green mosaic.
 *
 * Each tile's tint carries the strength of the move as well as its direction,
 * so a glance finds the hot corner of the market before reading any number.
 * The toggle switches between the two `kind` filters; the API caches each one
 * separately.
 *
 * @module pages/Dashboard/widgets/definitions/AshareSectorHeatWidget
 */
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { LayoutGrid } from 'lucide-react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { FeatureOff } from '@/components/FeatureOff';
import { cn } from '@/lib/utils';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useAshareSectors } from '../../hooks/useAshareDashboard';
import type { AshareSectorKind, AshareSectorItem, AshareSectors } from '../../utils/ashare';
import {
  AshareAsOf,
  AshareStatePanel,
  ashareViewState,
  moveTone,
  signedPercent,
} from './_asharePrimitives';

type SectorHeatConfig = Record<string, never>;

/** The two filters the endpoint accepts. */
const KIND_TABS: ReadonlyArray<{ kind: AshareSectorKind; labelKey: string }> = [
  { kind: 'industry', labelKey: 'dashboard.widgets.ashareSectorHeat.kind.industry' },
  { kind: 'concept', labelKey: 'dashboard.widgets.ashareSectorHeat.kind.concept' },
];

/** A move's tint: the stronger the move, the denser the wash. */
function tileBackground(changePct: number | null): string {
  if (changePct === null || changePct === 0) return 'var(--color-bg-subtle)';
  const strength = Math.min(58, 12 + Math.round(Math.abs(changePct) * 7));
  const tone = changePct > 0 ? 'var(--color-profit)' : 'var(--color-loss)';
  return `color-mix(in srgb, ${tone} ${strength}%, transparent)`;
}

export interface AshareSectorHeatViewProps {
  sectors: AshareSectors | null;
  kind: AshareSectorKind;
  onKindChange: (kind: AshareSectorKind) => void;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  asOf: number | null;
  refetch: () => void;
}

function SectorTile({ item }: { item: AshareSectorItem }) {
  return (
    <div
      className="rounded px-1.5 py-1 flex flex-col gap-0.5 min-w-0"
      style={{ backgroundColor: tileBackground(item.changePct) }}
      title={item.code || item.name}
    >
      <span className="text-[0.6875rem] truncate" style={{ color: 'var(--color-text-primary)' }}>
        {item.name}
      </span>
      <span className="dashboard-mono text-[0.625rem] tabular-nums" style={{ color: moveTone(item.changePct) }}>
        {signedPercent(item.changePct)}
      </span>
      {item.up !== null || item.down !== null ? (
        <span
          className="dashboard-mono text-[0.5625rem] tabular-nums truncate"
          style={{ color: 'var(--color-text-tertiary)' }}
        >
          {item.up ?? '—'}/{item.down ?? '—'}
          {item.leading ? ` · ${item.leading}` : ''}
        </span>
      ) : null}
    </div>
  );
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareSectorHeatView({
  sectors,
  kind,
  onKindChange,
  loading,
  error,
  stale,
  asOf,
  refetch,
}: AshareSectorHeatViewProps) {
  const { t } = useTranslation();
  const items = sectors?.items ?? [];
  const state = ashareViewState({ loading, error, count: items.length });

  return (
    <div className="h-full flex flex-col gap-1.5" data-testid="ashare-sector-heat">
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-0.5" role="tablist">
          {KIND_TABS.map((tab) => {
            const active = tab.kind === kind;
            return (
              <button
                key={tab.kind}
                type="button"
                role="tab"
                aria-selected={active}
                onClick={() => onKindChange(tab.kind)}
                className={cn('px-1.5 py-0.5 rounded text-[0.6875rem] widget-drag-cancel')}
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
          emptyIcon={<LayoutGrid className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
          emptyTitle={t('dashboard.widgets.ashareSectorHeat.empty')}
          emptyHint={t('dashboard.widgets.ashareSectorHeat.emptyHint')}
        />
      ) : (
        <div className="dash-scroll">
          <div className="grid grid-cols-2 gap-1">
            {items.map((item) => (
              <SectorTile key={item.code || item.name} item={item} />
            ))}
          </div>
        </div>
      )}
    </div>
  );
}

function AshareSectorHeatWidget(_props: WidgetRenderProps<SectorHeatConfig>) {
  const { t } = useTranslation();
  const marketEnabled = useFeatureEnabled('market');
  const [kind, setKind] = useState<AshareSectorKind>('industry');
  const sectors = useAshareSectors(kind, 50);

  if (!marketEnabled) {
    return <FeatureOff hint={t('dashboard.widgets.ashareSectorHeat.notEnabled')} />;
  }
  return (
    <AshareSectorHeatView
      sectors={sectors.sectors}
      kind={kind}
      onKindChange={setKind}
      loading={sectors.loading}
      error={sectors.error}
      stale={sectors.stale}
      asOf={sectors.asOf}
      refetch={sectors.refetch}
    />
  );
}

registerWidget<SectorHeatConfig>({
  type: 'ashare.sectorHeat',
  titleKey: 'dashboard.widgets.ashareSectorHeat.title',
  descriptionKey: 'dashboard.widgets.ashareSectorHeat.description',
  category: 'markets',
  icon: LayoutGrid,
  component: AshareSectorHeatWidget,
  defaultConfig: {},
  defaultSize: { w: 6, h: 16 },
  minSize: { w: 4, h: 10 },
  maxSize: { w: 12, h: 28 },
});

export default AshareSectorHeatWidget;
