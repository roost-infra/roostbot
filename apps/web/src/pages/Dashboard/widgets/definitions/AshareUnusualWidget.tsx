/**
 * `ashare.unusual` — the market's unusual-activity tape, one event type at a
 * time (ADR 0030 decision 4).
 *
 * The upstream's per-type `info` string is passed through untouched: its format
 * depends on the event type (a big buy is amount/price/change/turnover, a gap is
 * a price pair, …), so the widget prints the raw text instead of guessing what
 * its commas mean. The filter defaults to every type and the list keeps the
 * endpoint's newest-first order.
 *
 * @module pages/Dashboard/widgets/definitions/AshareUnusualWidget
 */
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Zap } from 'lucide-react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { FeatureOff } from '@/components/FeatureOff';
import { DASH } from '@/lib/format';
import { cn } from '@/lib/utils';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useAshareUnusual } from '../../hooks/useAshareDashboard';
import type { AshareUnusual, AshareUnusualItem, AshareUnusualType } from '../../utils/ashare';
import { AshareAsOf, AshareStatePanel, ashareViewState } from './_asharePrimitives';

type UnusualConfig = Record<string, never>;

/** The type filter's options: slug, upstream code (used when the wire omits the
 *  slug) and the label key. Order is the ADR's table order. */
const TYPE_OPTIONS: ReadonlyArray<{ slug: AshareUnusualType; code: number; labelKey: string }> = [
  { slug: 'rocket', code: 8201, labelKey: 'dashboard.widgets.ashareUnusual.types.rocket' },
  { slug: 'rebound', code: 8202, labelKey: 'dashboard.widgets.ashareUnusual.types.rebound' },
  { slug: 'big_buy', code: 8193, labelKey: 'dashboard.widgets.ashareUnusual.types.bigBuy' },
  { slug: 'seal_up', code: 4, labelKey: 'dashboard.widgets.ashareUnusual.types.sealUp' },
  { slug: 'open_down', code: 32, labelKey: 'dashboard.widgets.ashareUnusual.types.openDown' },
  { slug: 'big_bid', code: 64, labelKey: 'dashboard.widgets.ashareUnusual.types.bigBid' },
  { slug: 'auction_up', code: 8207, labelKey: 'dashboard.widgets.ashareUnusual.types.auctionUp' },
  { slug: 'gap_up_5d', code: 8209, labelKey: 'dashboard.widgets.ashareUnusual.types.gapUp5d' },
  { slug: 'gap_up', code: 8211, labelKey: 'dashboard.widgets.ashareUnusual.types.gapUp' },
  { slug: 'high_60d', code: 8213, labelKey: 'dashboard.widgets.ashareUnusual.types.high60d' },
  { slug: 'surge_60d', code: 8215, labelKey: 'dashboard.widgets.ashareUnusual.types.surge60d' },
  {
    slug: 'accelerate_down',
    code: 8204,
    labelKey: 'dashboard.widgets.ashareUnusual.types.accelerateDown',
  },
  { slug: 'plunge', code: 8203, labelKey: 'dashboard.widgets.ashareUnusual.types.plunge' },
  { slug: 'big_sell', code: 8194, labelKey: 'dashboard.widgets.ashareUnusual.types.bigSell' },
  { slug: 'seal_down', code: 8, labelKey: 'dashboard.widgets.ashareUnusual.types.sealDown' },
  { slug: 'open_up', code: 16, labelKey: 'dashboard.widgets.ashareUnusual.types.openUp' },
  { slug: 'big_ask', code: 128, labelKey: 'dashboard.widgets.ashareUnusual.types.bigAsk' },
  { slug: 'auction_down', code: 8208, labelKey: 'dashboard.widgets.ashareUnusual.types.auctionDown' },
  { slug: 'gap_down_5d', code: 8210, labelKey: 'dashboard.widgets.ashareUnusual.types.gapDown5d' },
  { slug: 'gap_down', code: 8212, labelKey: 'dashboard.widgets.ashareUnusual.types.gapDown' },
  { slug: 'low_60d', code: 8214, labelKey: 'dashboard.widgets.ashareUnusual.types.low60d' },
  { slug: 'slump_60d', code: 8216, labelKey: 'dashboard.widgets.ashareUnusual.types.slump60d' },
];

/** The label key for a slug, for the rows that carry a recognised one. */
const TYPE_LABEL_KEYS: ReadonlyMap<string, string> = new Map(
  TYPE_OPTIONS.map((option) => [option.slug, option.labelKey]),
);

/** The slug for an upstream type code, for a row whose `type` slug is absent. */
const TYPE_BY_CODE: ReadonlyMap<number, AshareUnusualType> = new Map(
  TYPE_OPTIONS.map((option) => [option.code, option.slug]),
);

/** The type a row names: its slug, else the slug its code maps to. */
function slugOf(item: AshareUnusualItem): AshareUnusualType | null {
  if (item.type !== null) return item.type;
  return item.typeCode === null ? null : (TYPE_BY_CODE.get(item.typeCode) ?? null);
}

export interface AshareUnusualViewProps {
  unusual: AshareUnusual | null;
  type: AshareUnusualType | null;
  onTypeChange: (type: AshareUnusualType | null) => void;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  asOf: number | null;
  refetch: () => void;
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareUnusualView({
  unusual,
  type,
  onTypeChange,
  loading,
  error,
  stale,
  asOf,
  refetch,
}: AshareUnusualViewProps) {
  const { t } = useTranslation();
  const items = unusual?.items ?? [];
  const state = ashareViewState({ loading, error, count: items.length });

  return (
    <div className="h-full flex flex-col gap-1.5" data-testid="ashare-unusual">
      <div className="flex items-center justify-between gap-2">
        <select
          value={type ?? ''}
          onChange={(event) =>
            onTypeChange(event.target.value === '' ? null : (event.target.value as AshareUnusualType))
          }
          aria-label={t('dashboard.widgets.ashareUnusual.filter')}
          className="dashboard-mono text-[0.6875rem] rounded px-1 py-0.5 max-w-44 widget-drag-cancel"
          style={{
            color: 'var(--color-text-primary)',
            backgroundColor: 'var(--color-bg-subtle)',
            border: '1px solid var(--color-border-muted)',
          }}
        >
          <option value="">{t('dashboard.widgets.ashareUnusual.allTypes')}</option>
          {TYPE_OPTIONS.map((option) => (
            <option key={option.slug} value={option.slug}>
              {t(option.labelKey)}
            </option>
          ))}
        </select>
        <AshareAsOf asOf={asOf} stale={stale} />
      </div>

      {state !== 'ready' ? (
        <AshareStatePanel
          state={state}
          onRetry={refetch}
          emptyIcon={<Zap className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
          emptyTitle={t('dashboard.widgets.ashareUnusual.empty')}
          emptyHint={t('dashboard.widgets.ashareUnusual.emptyHint')}
        />
      ) : (
        <div className="dash-scroll">
          <table className="w-full text-[0.6875rem] dashboard-mono tabular-nums">
            <thead>
              <tr style={{ color: 'var(--color-text-tertiary)' }}>
                <th className="text-left font-normal pb-1">{t('dashboard.widgets.ashareUnusual.columns.time')}</th>
                <th className="text-left font-normal pb-1">{t('dashboard.widgets.ashareUnusual.columns.name')}</th>
                <th className="text-left font-normal pb-1">{t('dashboard.widgets.ashareUnusual.columns.type')}</th>
                <th className="text-left font-normal pb-1">{t('dashboard.widgets.ashareUnusual.columns.info')}</th>
              </tr>
            </thead>
            <tbody>
              {items.map((item, index) => {
                const slug = slugOf(item);
                const labelKey = slug === null ? null : TYPE_LABEL_KEYS.get(slug);
                return (
                  <tr key={`${item.time}-${item.symbol}-${index}`} title={item.symbol}>
                    <td className="text-left py-0.5 pr-1" style={{ color: 'var(--color-text-tertiary)' }}>
                      {item.time || DASH}
                    </td>
                    <td
                      className="text-left py-0.5 pr-1 max-w-24 truncate"
                      style={{ color: 'var(--color-text-primary)' }}
                    >
                      {item.name}
                    </td>
                    <td className="text-left py-0.5 pr-1 max-w-24 truncate" style={{ color: 'var(--color-text-secondary)' }}>
                      {labelKey ? t(labelKey) : (slug ?? DASH)}
                    </td>
                    <td
                      className={cn('text-left py-0.5 max-w-40 truncate')}
                      style={{ color: 'var(--color-text-tertiary)' }}
                      title={item.info ?? undefined}
                    >
                      {item.info ?? DASH}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}

function AshareUnusualWidget(_props: WidgetRenderProps<UnusualConfig>) {
  const { t } = useTranslation();
  const marketEnabled = useFeatureEnabled('market');
  const [type, setType] = useState<AshareUnusualType | null>(null);
  const unusual = useAshareUnusual(type);

  if (!marketEnabled) {
    return <FeatureOff hint={t('dashboard.widgets.ashareUnusual.notEnabled')} />;
  }
  return (
    <AshareUnusualView
      unusual={unusual.unusual}
      type={type}
      onTypeChange={setType}
      loading={unusual.loading}
      error={unusual.error}
      stale={unusual.stale}
      asOf={unusual.asOf}
      refetch={unusual.refetch}
    />
  );
}

registerWidget<UnusualConfig>({
  type: 'ashare.unusual',
  titleKey: 'dashboard.widgets.ashareUnusual.title',
  descriptionKey: 'dashboard.widgets.ashareUnusual.description',
  category: 'markets',
  icon: Zap,
  component: AshareUnusualWidget,
  defaultConfig: {},
  defaultSize: { w: 6, h: 14 },
  minSize: { w: 4, h: 9 },
  maxSize: { w: 12, h: 30 },
});

export default AshareUnusualWidget;
