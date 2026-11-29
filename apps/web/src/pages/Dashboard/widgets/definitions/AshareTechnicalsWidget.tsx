/**
 * `ashare.technicals` — the selected A-share's computed tape.
 *
 * One read of `/market-data/indicators/{symbol}` returns the daily bars and the
 * MA / MACD / RSI lines aligned to them, so this widget never computes an
 * indicator itself: it only scales what the server computed. The symbol is the
 * widget's config, defaulting to 600519.SH.
 *
 * @module pages/Dashboard/widgets/definitions/AshareTechnicalsWidget
 */
import { useTranslation } from 'react-i18next';
import { CandlestickChart } from 'lucide-react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { FeatureOff } from '@/components/FeatureOff';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useAshareTechnicals } from '../../hooks/useAshareDashboard';
import type { AshareIndicators } from '../../utils/ashare';
import { AshareAsOf, AshareStatePanel, ashareViewState } from './_asharePrimitives';

/** The symbol a fresh technicals widget opens on. */
const DEFAULT_SYMBOL = '600519.SH';

/** The symbols the select offers; the config keeps whatever was chosen. */
const SYMBOL_OPTIONS: ReadonlyArray<{ value: string; label: string }> = [
  { value: '600519.SH', label: '600519.SH · 贵州茅台' },
  { value: '000001.SZ', label: '000001.SZ · 平安银行' },
  { value: '300750.SZ', label: '300750.SZ · 宁德时代' },
  { value: '601318.SH', label: '601318.SH · 中国平安' },
  { value: '600036.SH', label: '600036.SH · 招商银行' },
  { value: '000300.SH', label: '000300.SH · 沪深300' },
];

interface TechnicalsConfig {
  symbol: string;
}

/** One drawable line, aligned to the bars (nulls are warm-up gaps). */
interface ChartSeries {
  key: string;
  values: Array<number | null>;
  color: string;
  dashed?: boolean;
}

const UP = 'var(--color-profit)';
const DOWN = 'var(--color-loss)';
const NEUTRAL = 'var(--color-text-tertiary)';

function domainOf(series: readonly ChartSeries[]): [number, number] | null {
  let min = Infinity;
  let max = -Infinity;
  for (const line of series) {
    for (const value of line.values) {
      if (value === null) continue;
      if (value < min) min = value;
      if (value > max) max = value;
    }
  }
  if (!Number.isFinite(min) || !Number.isFinite(max)) return null;
  if (min === max) return [min - 1, max + 1];
  return [min, max];
}

/** `M x y L x y …` per contiguous run, so a warm-up gap breaks the line. */
function pathOf(values: Array<number | null>, [min, max]: [number, number], height: number): string {
  const span = max - min || 1;
  const n = values.length;
  let path = '';
  let drawing = false;
  for (let i = 0; i < n; i += 1) {
    const value = values[i];
    if (value === null || !Number.isFinite(value)) {
      drawing = false;
      continue;
    }
    const x = n > 1 ? (i / (n - 1)) * 100 : 50;
    const y = (1 - (value - min) / span) * height;
    path += `${drawing ? 'L' : 'M'}${x.toFixed(2)} ${y.toFixed(2)} `;
    drawing = true;
  }
  return path.trim();
}

/** A rescaled SVG line chart; `bars` draws the MACD histogram behind the lines. */
function MiniChart({
  series,
  bars,
  guides,
  domain,
  height = 34,
  testId,
}: {
  series: readonly ChartSeries[];
  bars?: Array<number | null>;
  guides?: number[];
  domain?: [number, number];
  height?: number;
  testId: string;
}) {
  const resolved = domain ?? domainOf(series);
  return (
    <svg
      viewBox={`0 0 100 ${height}`}
      preserveAspectRatio="none"
      className="w-full"
      style={{ height: `${height}px` }}
      role="img"
      data-testid={testId}
    >
      {guides?.map((guide) => {
        const [min, max] = resolved ?? [0, 100];
        const y = (1 - (guide - min) / (max - min || 1)) * height;
        return (
          <line
            key={guide}
            x1={0}
            x2={100}
            y1={y}
            y2={y}
            stroke={NEUTRAL}
            strokeWidth={0.5}
            strokeDasharray="2 2"
            opacity={0.5}
            vectorEffect="non-scaling-stroke"
          />
        );
      })}
      {resolved && bars
        ? (() => {
            const [min, max] = resolved;
            const span = max - min || 1;
            const zero = (1 - (0 - min) / span) * height;
            const width = bars.length > 1 ? 100 / bars.length : 100;
            return bars.map((value, index) => {
              if (value === null || !Number.isFinite(value)) return null;
              const y = (1 - (value - min) / span) * height;
              return (
                <rect
                  key={index}
                  x={index * width + width * 0.15}
                  y={Math.min(y, zero)}
                  width={width * 0.7}
                  height={Math.max(0.2, Math.abs(zero - y))}
                  fill={value >= 0 ? UP : DOWN}
                  opacity={0.5}
                />
              );
            });
          })()
        : null}
      {resolved
        ? series.map((line) => {
            const path = pathOf(line.values, resolved, height);
            if (!path) return null;
            return (
              <path
                key={line.key}
                d={path}
                fill="none"
                stroke={line.color}
                strokeWidth={1}
                strokeDasharray={line.dashed ? '3 2' : undefined}
                vectorEffect="non-scaling-stroke"
              />
            );
          })
        : null}
    </svg>
  );
}

function Legend({ items }: { items: ReadonlyArray<{ key: string; label: string; color: string }> }) {
  return (
    <div className="flex items-center gap-2 flex-wrap" style={{ color: 'var(--color-text-tertiary)' }}>
      {items.map((item) => (
        <span key={item.key} className="inline-flex items-center gap-1 text-[0.5625rem] dashboard-mono">
          <span className="inline-block rounded-full" style={{ width: 5, height: 5, backgroundColor: item.color }} />
          {item.label}
        </span>
      ))}
    </div>
  );
}

export interface AshareTechnicalsViewProps {
  symbol: string;
  onSymbolChange: (symbol: string) => void;
  indicators: AshareIndicators | null;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  asOf: number | null;
  refetch: () => void;
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareTechnicalsView({
  symbol,
  onSymbolChange,
  indicators,
  loading,
  error,
  stale,
  asOf,
  refetch,
}: AshareTechnicalsViewProps) {
  const { t } = useTranslation();
  const bars = indicators?.bars ?? [];
  const state = ashareViewState({ loading, error, count: bars.length });

  const closeSeries: ChartSeries[] = [
    { key: 'close', values: bars.map((bar) => bar.close), color: 'var(--color-text-primary)' },
    ...['ma5', 'ma20', 'ma60']
      .filter((key) => indicators?.lines.ma[key]?.some((value) => value !== null))
      .map((key) => ({
        key,
        values: indicators?.lines.ma[key] ?? [],
        color: key === 'ma5' ? UP : key === 'ma20' ? 'var(--color-accent-primary)' : DOWN,
        dashed: key === 'ma60',
      })),
  ];

  const macdLines: ChartSeries[] = [
    { key: 'dif', values: indicators?.lines.macd.dif ?? [], color: 'var(--color-accent-primary)' },
    { key: 'dea', values: indicators?.lines.macd.dea ?? [], color: 'var(--color-warning)' },
  ];
  const macdHist = indicators?.lines.macd.hist ?? [];

  const rsiLines: ChartSeries[] = [
    { key: 'rsi6', values: indicators?.lines.rsi.rsi6 ?? [], color: UP },
    { key: 'rsi12', values: indicators?.lines.rsi.rsi12 ?? [], color: 'var(--color-accent-primary)' },
    { key: 'rsi24', values: indicators?.lines.rsi.rsi24 ?? [], color: DOWN, dashed: true },
  ];
  const hasRsi = rsiLines.some((line) => line.values.some((value) => value !== null));

  const macdDomain = (() => {
    const domain = domainOf(macdLines);
    if (domain === null) return null;
    // Include the histogram so its zero line stays inside the plot.
    const values = macdHist.filter((value): value is number => value !== null);
    if (values.length === 0) return domain;
    const min = Math.min(domain[0], ...values);
    const max = Math.max(domain[1], ...values);
    return [min, max] as [number, number];
  })();

  const lastClose = bars.length > 0 ? bars[bars.length - 1].close : null;

  return (
    <div className="h-full flex flex-col gap-1.5" data-testid="ashare-technicals">
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-2 min-w-0">
          <select
            value={symbol}
            onChange={(event) => onSymbolChange(event.target.value)}
            aria-label={t('dashboard.widgets.ashareTechnicals.symbol')}
            className="dashboard-mono text-[0.6875rem] rounded px-1 py-0.5 max-w-44 widget-drag-cancel"
            style={{
              color: 'var(--color-text-primary)',
              backgroundColor: 'var(--color-bg-subtle)',
              border: '1px solid var(--color-border-muted)',
            }}
          >
            {SYMBOL_OPTIONS.some((option) => option.value === symbol) ? null : (
              <option value={symbol}>{symbol}</option>
            )}
            {SYMBOL_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
          </select>
          {lastClose !== null ? (
            <span className="dashboard-mono text-sm tabular-nums" style={{ color: 'var(--color-text-primary)' }}>
              {lastClose.toFixed(2)}
            </span>
          ) : null}
        </div>
        <AshareAsOf asOf={asOf} stale={stale} />
      </div>

      {state !== 'ready' ? (
        <AshareStatePanel
          state={state}
          onRetry={refetch}
          emptyIcon={<CandlestickChart className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
          emptyTitle={t('dashboard.widgets.ashareTechnicals.empty')}
          emptyHint={t('dashboard.widgets.ashareTechnicals.emptyHint')}
        />
      ) : (
        <div className="flex flex-col gap-1.5 dash-scroll">
          <section>
            <Legend
              items={[
                { key: 'ma5', label: 'MA5', color: UP },
                { key: 'ma20', label: 'MA20', color: 'var(--color-accent-primary)' },
                { key: 'ma60', label: 'MA60', color: DOWN },
              ]}
            />
            <MiniChart series={closeSeries} testId="ashare-technicals-ma" />
          </section>
          <section>
            <Legend
              items={[
                { key: 'dif', label: 'DIF', color: 'var(--color-accent-primary)' },
                { key: 'dea', label: 'DEA', color: 'var(--color-warning)' },
              ]}
            />
            <MiniChart series={macdLines} bars={macdHist} domain={macdDomain ?? undefined} testId="ashare-technicals-macd" />
          </section>
          <section>
            <Legend
              items={[
                { key: 'rsi6', label: 'RSI6', color: UP },
                { key: 'rsi12', label: 'RSI12', color: 'var(--color-accent-primary)' },
                { key: 'rsi24', label: 'RSI24', color: DOWN },
              ]}
            />
            {hasRsi ? (
              <MiniChart series={rsiLines} guides={[30, 70]} domain={[0, 100]} height={26} testId="ashare-technicals-rsi" />
            ) : (
              <div className="text-[0.625rem]" style={{ color: 'var(--color-text-tertiary)' }}>
                {t('dashboard.widgets.ashareTechnicals.waiting')}
              </div>
            )}
          </section>
        </div>
      )}
    </div>
  );
}

function AshareTechnicalsWidget({ instance, updateConfig }: WidgetRenderProps<TechnicalsConfig>) {
  const { t } = useTranslation();
  const marketEnabled = useFeatureEnabled('market');
  const symbol = instance.config?.symbol || DEFAULT_SYMBOL;
  const technicals = useAshareTechnicals(symbol);

  if (!marketEnabled) {
    return <FeatureOff hint={t('dashboard.widgets.ashareTechnicals.notEnabled')} />;
  }
  return (
    <AshareTechnicalsView
      symbol={symbol}
      onSymbolChange={(next) => updateConfig({ symbol: next })}
      indicators={technicals.indicators}
      loading={technicals.loading}
      error={technicals.error}
      stale={technicals.stale}
      asOf={technicals.asOf}
      refetch={technicals.refetch}
    />
  );
}

registerWidget<TechnicalsConfig>({
  type: 'ashare.technicals',
  titleKey: 'dashboard.widgets.ashareTechnicals.title',
  descriptionKey: 'dashboard.widgets.ashareTechnicals.description',
  category: 'markets',
  icon: CandlestickChart,
  component: AshareTechnicalsWidget,
  defaultConfig: { symbol: DEFAULT_SYMBOL },
  defaultSize: { w: 6, h: 20 },
  minSize: { w: 4, h: 12 },
  maxSize: { w: 12, h: 30 },
});

export default AshareTechnicalsWidget;
