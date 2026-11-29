/**
 * `ashare.limitPools` — the limit-up / limit-down / broken-seal pools of one
 * trading day (ADR 0030 decision 4).
 *
 * One read of `/ashare/limit-pools` gives one pool. The three tabs are three
 * cache entries on the server, so switching one is a read that may already be
 * warm. The header prints the *actual* data day the endpoint answered: on a
 * weekend or before the open the upstream falls back to the last trading day,
 * and the day the widget asked for is then not the day it got.
 *
 * @module pages/Dashboard/widgets/definitions/AshareLimitPoolsWidget
 */
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Layers } from 'lucide-react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { FeatureOff } from '@/components/FeatureOff';
import { useLocale } from '@/hooks/useLocale';
import { compactNumber, DASH, fixed2, formatCalendarDay, integer } from '@/lib/format';
import { cn } from '@/lib/utils';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useAshareLimitPools } from '../../hooks/useAshareDashboard';
import type {
  AshareLimitPoolItem,
  AshareLimitPoolKind,
  AshareLimitPools,
} from '../../utils/ashare';
import {
  AshareAsOf,
  AshareStatePanel,
  ashareViewState,
  moveTone,
  signedPercent,
} from './_asharePrimitives';

type LimitPoolsConfig = Record<string, never>;

/** The tabs, in the order the ADR names the pools. */
const KIND_TABS: ReadonlyArray<{ kind: AshareLimitPoolKind; labelKey: string }> = [
  { kind: 'up', labelKey: 'dashboard.widgets.ashareLimitPools.kinds.up' },
  { kind: 'down', labelKey: 'dashboard.widgets.ashareLimitPools.kinds.down' },
  { kind: 'broken', labelKey: 'dashboard.widgets.ashareLimitPools.kinds.broken' },
];

/** A table column: the header's key and how one row fills it. */
interface PoolColumn {
  key: string;
  labelKey: string;
  cell: (row: AshareLimitPoolItem, locale: string) => string;
}

/**
 * The columns per pool, from ADR 0030 decision 4: the shared six columns are
 * name / price / change / seal amount / boards / first seal, with the two
 * kind-specific meanings swapped in where the upstream measures something else
 * (down: consecutive limit-downs and opens; broken: the would-be seal price and
 * the amplitude).
 */
const COLUMNS: Record<AshareLimitPoolKind, ReadonlyArray<PoolColumn>> = {
  up: [
    { key: 'name', labelKey: 'dashboard.widgets.ashareLimitPools.columns.name', cell: (row) => row.name },
    {
      key: 'price',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.price',
      cell: (row, locale) => (row.price === null ? DASH : fixed2(row.price, locale)),
    },
    {
      key: 'change',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.change',
      cell: (row) => signedPercent(row.changePct),
    },
    {
      key: 'sealAmount',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.sealAmount',
      cell: (row, locale) => (row.sealAmount === null ? DASH : compactNumber(row.sealAmount, locale)),
    },
    {
      key: 'boards',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.boards',
      cell: (row, locale) => (row.boards === null ? DASH : integer(row.boards, locale)),
    },
    {
      key: 'firstSeal',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.firstSeal',
      cell: (row) => row.firstSealTime ?? DASH,
    },
  ],
  down: [
    { key: 'name', labelKey: 'dashboard.widgets.ashareLimitPools.columns.name', cell: (row) => row.name },
    {
      key: 'price',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.price',
      cell: (row, locale) => (row.price === null ? DASH : fixed2(row.price, locale)),
    },
    {
      key: 'change',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.change',
      cell: (row) => signedPercent(row.changePct),
    },
    {
      key: 'sealAmount',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.sealAmount',
      cell: (row, locale) => (row.sealAmount === null ? DASH : compactNumber(row.sealAmount, locale)),
    },
    {
      key: 'continuousBoards',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.continuousBoards',
      cell: (row, locale) => (row.boards === null ? DASH : integer(row.boards, locale)),
    },
    {
      key: 'openTimes',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.openTimes',
      cell: (row, locale) => (row.brokenTimes === null ? DASH : integer(row.brokenTimes, locale)),
    },
  ],
  broken: [
    { key: 'name', labelKey: 'dashboard.widgets.ashareLimitPools.columns.name', cell: (row) => row.name },
    {
      key: 'price',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.price',
      cell: (row, locale) => (row.price === null ? DASH : fixed2(row.price, locale)),
    },
    {
      key: 'change',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.change',
      cell: (row) => signedPercent(row.changePct),
    },
    {
      key: 'limitPrice',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.limitPrice',
      cell: (row, locale) => (row.limitPrice === null ? DASH : fixed2(row.limitPrice, locale)),
    },
    {
      key: 'amplitude',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.amplitude',
      cell: (row, locale) => (row.amplitude === null ? DASH : `${fixed2(row.amplitude, locale)}%`),
    },
    {
      key: 'firstSeal',
      labelKey: 'dashboard.widgets.ashareLimitPools.columns.firstSeal',
      cell: (row) => row.firstSealTime ?? DASH,
    },
  ],
};

/** The first column is the name; every other column is a figure. */
function alignOf(index: number): 'left' | 'right' {
  return index === 0 ? 'left' : 'right';
}

export interface AshareLimitPoolsViewProps {
  limitPools: AshareLimitPools | null;
  kind: AshareLimitPoolKind;
  onKindChange: (kind: AshareLimitPoolKind) => void;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  asOf: number | null;
  refetch: () => void;
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareLimitPoolsView({
  limitPools,
  kind,
  onKindChange,
  loading,
  error,
  stale,
  asOf,
  refetch,
}: AshareLimitPoolsViewProps) {
  const { t } = useTranslation();
  const locale = useLocale();
  const items = limitPools?.items ?? [];
  const state = ashareViewState({ loading, error, count: items.length });
  const columns = COLUMNS[kind];

  return (
    <div className="h-full flex flex-col gap-1.5" data-testid="ashare-limit-pools">
      <div className="flex items-start justify-between gap-2 flex-wrap">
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
                className={cn(
                  'px-1.5 py-0.5 rounded text-[0.6875rem] widget-drag-cancel',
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
        <div className="flex items-center gap-2 min-w-0">
          {limitPools?.date ? (
            <span
              className="text-[0.625rem] dashboard-mono truncate"
              style={{ color: 'var(--color-text-tertiary)' }}
              data-testid="ashare-limit-pools-date"
            >
              {t('dashboard.widgets.ashareLimitPools.dataDate', {
                date: formatCalendarDay(limitPools.date, locale),
              })}
            </span>
          ) : null}
          <AshareAsOf asOf={asOf} stale={stale} />
        </div>
      </div>

      {state !== 'ready' ? (
        <AshareStatePanel
          state={state}
          onRetry={refetch}
          emptyIcon={<Layers className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
          emptyTitle={t('dashboard.widgets.ashareLimitPools.empty')}
          emptyHint={t('dashboard.widgets.ashareLimitPools.emptyHint')}
        />
      ) : (
        <div className="dash-scroll">
          <table className="w-full text-[0.6875rem] dashboard-mono tabular-nums">
            <thead>
              <tr style={{ color: 'var(--color-text-tertiary)' }}>
                {columns.map((column, index) => (
                  <th
                    key={column.key}
                    className={cn('font-normal pb-1', alignOf(index) === 'left' ? 'text-left' : 'text-right')}
                  >
                    {t(column.labelKey)}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {items.map((row) => (
                <tr key={row.symbol} title={row.symbol}>
                  {columns.map((column, index) => (
                    <td
                      key={column.key}
                      className={cn(
                        'py-0.5',
                        alignOf(index) === 'left' ? 'text-left max-w-28 truncate' : 'text-right',
                      )}
                      style={{
                        color:
                          column.key === 'name'
                            ? 'var(--color-text-primary)'
                            : column.key === 'change'
                              ? moveTone(row.changePct)
                              : 'var(--color-text-secondary)',
                      }}
                    >
                      {column.cell(row, locale)}
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}

function AshareLimitPoolsWidget(_props: WidgetRenderProps<LimitPoolsConfig>) {
  const { t } = useTranslation();
  const marketEnabled = useFeatureEnabled('market');
  const [kind, setKind] = useState<AshareLimitPoolKind>('up');
  const pools = useAshareLimitPools(kind);

  if (!marketEnabled) {
    return <FeatureOff hint={t('dashboard.widgets.ashareLimitPools.notEnabled')} />;
  }
  return (
    <AshareLimitPoolsView
      limitPools={pools.limitPools}
      kind={kind}
      onKindChange={setKind}
      loading={pools.loading}
      error={pools.error}
      stale={pools.stale}
      asOf={pools.asOf}
      refetch={pools.refetch}
    />
  );
}

registerWidget<LimitPoolsConfig>({
  type: 'ashare.limitPools',
  titleKey: 'dashboard.widgets.ashareLimitPools.title',
  descriptionKey: 'dashboard.widgets.ashareLimitPools.description',
  category: 'markets',
  icon: Layers,
  component: AshareLimitPoolsWidget,
  defaultConfig: {},
  defaultSize: { w: 6, h: 16 },
  minSize: { w: 4, h: 10 },
  maxSize: { w: 12, h: 28 },
});

export default AshareLimitPoolsWidget;
