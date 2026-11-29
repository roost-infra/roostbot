/**
 * `ashare.comboRisk` — the reader's watchlist read as one portfolio.
 *
 * One read of `/ashare/combo-risk` returns the whole book: annualized
 * volatility, max drawdown, Sharpe and beta, how concentrated it is, and the
 * cross-holdings correlation matrix. The symbols come from the dashboard's
 * watchlist (uppercased, deduped, order kept, capped at 10), and the reader can
 * split the book equally or by their own weights — the weights travel in
 * watchlist order, and an all-zero custom split falls back to equal so the
 * endpoint always has a portfolio to answer for.
 *
 * A window with fewer than 60 aligned trading days is a 422
 * `insufficient_history` refusal, not a failure: it says the data is too short
 * for the question, so that is drawn as its own message rather than the
 * generic error.
 *
 * @module pages/Dashboard/widgets/definitions/AshareComboRiskWidget
 */
import { useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import { AlertTriangle, Grid3x3, RotateCw } from 'lucide-react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { FeatureOff } from '@/components/FeatureOff';
import { useLocale } from '@/hooks/useLocale';
import { apiErrorCoded, apiErrorStatus } from '@/api/errors';
import { DASH, fixed2, grouped } from '@/lib/format';
import { cn } from '@/lib/utils';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useDashboardContext } from '../framework/DashboardDataContext';
import { useAshareComboRisk } from '../../hooks/useAshareDashboard';
import type { AshareComboRisk, AshareComboRiskMatrix } from '../../utils/ashare';
import {
  AshareAsOf,
  AshareStatePanel,
  ashareViewState,
  moveTone,
} from './_asharePrimitives';

/** How the reader splits the book between the watchlist symbols. */
export type AshareComboRiskWeightMode = 'equal' | 'custom';

/** Config: the split a fresh widget opens on, the reader's weights, and the window. */
export interface ComboRiskConfig {
  weightMode?: AshareComboRiskWeightMode;
  /** Custom weights by symbol; sent in watchlist order. */
  weights?: Record<string, number>;
  /** Look-back in trading days. */
  days?: number;
}

const DEFAULT_DAYS = 120;
/** The endpoint's own cap; more holdings than this read as one wide book. */
const MAX_SYMBOLS = 10;

const WEIGHT_MODES: ReadonlyArray<{ mode: AshareComboRiskWeightMode; labelKey: string }> = [
  { mode: 'equal', labelKey: 'dashboard.widgets.ashareComboRisk.weightMode.equal' },
  { mode: 'custom', labelKey: 'dashboard.widgets.ashareComboRisk.weightMode.custom' },
];

/** The watchlist's symbols as the request wants them: uppercase, deduped, capped. */
function normalizeSymbols(rows: ReadonlyArray<{ symbol: string }>): string[] {
  const seen = new Set<string>();
  const symbols: string[] = [];
  for (const row of rows) {
    const symbol = String(row.symbol ?? '').trim().toUpperCase();
    if (!symbol || seen.has(symbol)) continue;
    seen.add(symbol);
    symbols.push(symbol);
    if (symbols.length >= MAX_SYMBOLS) break;
  }
  return symbols;
}

/** A finite count out of the 422 detail, or null when the server omitted it. */
function countOf(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

/** The short-history refusal, unpacked from the coded 422 detail. */
function insufficiencyOf(error: Error | null): { available: number | null; minimum: number | null } | null {
  if (!error) return null;
  const coded = apiErrorCoded(error, 'insufficient_history');
  if (coded) {
    return { available: countOf(coded.available_days), minimum: countOf(coded.minimum_days) };
  }
  // A 422 without the coded detail is still the same refusal: the window was
  // too short, so lead with that rather than the generic failure sentence.
  return apiErrorStatus(error) === 422 ? { available: null, minimum: null } : null;
}

/** A decimal rate as a percent, `0.1834` → `18.34%`; null keeps the dash. */
function percentOf(value: number | null, locale: string): string {
  return value === null ? DASH : `${fixed2(value * 100, locale)}%`;
}

/** A plain figure with two decimals; null keeps the dash. */
function figureOf(value: number | null, locale: string): string {
  return value === null ? DASH : fixed2(value, locale);
}

/** `600519.SH` → `600519`, the short label an axis can hold. */
function shortSymbol(symbol: string): string {
  const dot = symbol.indexOf('.');
  return dot > 0 ? symbol.slice(0, dot) : symbol;
}

/** A correlation cell's fill: green for co-movement, red for offset, muted at 0. */
function corrFill(value: number | null): string {
  if (value === null || value === 0) return 'var(--color-bg-subtle)';
  return value > 0 ? 'var(--color-profit)' : 'var(--color-loss)';
}

// A 6-digit code at this size fits inside one cell at every book size the
// endpoint allows (2..10 symbols); a narrower cell overlapped the labels.
const CELL = 26;
const LABEL_W = 52;
const LABEL_H = 14;
const LABEL_FONT = 5;

/**
 * The N×N correlation heatmap, drawn as plain SVG so the widget adds no chart
 * dependency: one cell per pair, opacity tracking |corr|, the diagonal a full
 * green because a series is always perfectly correlated with itself.
 */
function CorrelationMatrix({ matrix }: { matrix: AshareComboRiskMatrix }) {
  const { t } = useTranslation();
  const symbols = matrix.symbols;
  const size = symbols.length;
  const width = LABEL_W + size * CELL;
  const height = LABEL_H + size * CELL;
  const label = t('dashboard.widgets.ashareComboRisk.correlation');

  return (
    <svg
      viewBox={`0 0 ${width} ${height}`}
      preserveAspectRatio="xMidYMid meet"
      className="w-full"
      style={{ maxHeight: 240 }}
      role="img"
      aria-label={label}
      data-testid="ashare-combo-risk-matrix"
    >
      {symbols.map((symbol, column) => (
        <text
          key={`col-${symbol}`}
          x={LABEL_W + column * CELL + CELL / 2}
          y={LABEL_H - 4}
          textAnchor="middle"
          fontSize={LABEL_FONT}
          fill="var(--color-text-tertiary)"
        >
          {shortSymbol(symbol)}
        </text>
      ))}
      {symbols.map((symbol, row) => (
        <text
          key={`row-${symbol}`}
          x={LABEL_W - 3}
          y={LABEL_H + row * CELL + CELL / 2 + 2}
          textAnchor="end"
          fontSize={LABEL_FONT}
          fill="var(--color-text-tertiary)"
        >
          {shortSymbol(symbol)}
        </text>
      ))}
      {symbols.map((rowSymbol, row) =>
        symbols.map((columnSymbol, column) => {
          const value = matrix.corr[row]?.[column] ?? null;
          return (
            <rect
              key={`${rowSymbol}-${columnSymbol}`}
              x={LABEL_W + column * CELL + 1}
              y={LABEL_H + row * CELL + 1}
              width={CELL - 2}
              height={CELL - 2}
              rx={1}
              fill={corrFill(value)}
              opacity={value === null ? 0.35 : Math.max(0.12, Math.abs(value))}
              data-testid="ashare-combo-risk-cell"
              data-corr={value === null ? '' : String(value)}
            >
              <title>
                {`${rowSymbol} / ${columnSymbol}: ${value === null ? DASH : value.toFixed(2)}`}
              </title>
            </rect>
          );
        }),
      )}
    </svg>
  );
}

/** One figure in the metrics strip. */
function MetricCard({ label, value, tone }: { label: string; value: string; tone?: string }) {
  return (
    <div
      className="rounded px-1.5 py-1 flex flex-col gap-0.5 min-w-0"
      style={{ backgroundColor: 'var(--color-bg-subtle)' }}
    >
      <span
        className="text-[0.5625rem] uppercase tracking-[0.12em] truncate"
        style={{ color: 'var(--color-text-tertiary)' }}
      >
        {label}
      </span>
      <span
        className="dashboard-mono text-sm tabular-nums truncate"
        style={{ color: tone ?? 'var(--color-text-primary)' }}
      >
        {value}
      </span>
    </div>
  );
}

/** The coded 422 drawn as advice instead of a failure. */
function InsufficientHistoryPanel({
  available,
  minimum,
  onRetry,
}: {
  available: number | null;
  minimum: number | null;
  onRetry: () => void;
}) {
  const { t } = useTranslation();
  return (
    <div
      className="h-full min-h-24 flex flex-col items-center justify-center gap-2 px-4 py-6 text-center"
      role="alert"
      data-testid="ashare-combo-risk-insufficient"
    >
      <AlertTriangle className="h-4 w-4" style={{ color: 'var(--color-warning)' }} />
      <p className="text-xs" style={{ color: 'var(--color-text-secondary)' }}>
        {t('dashboard.widgets.ashareComboRisk.insufficientHistory', {
          available: available ?? DASH,
          minimum: minimum ?? DASH,
        })}
      </p>
      <p className="text-[0.6875rem]" style={{ color: 'var(--color-text-tertiary)' }}>
        {t('dashboard.widgets.ashareComboRisk.insufficientHistoryHint')}
      </p>
      <button
        type="button"
        onClick={onRetry}
        className="dash-link flex items-center gap-1 text-[0.6875rem] widget-drag-cancel tap-target"
      >
        <RotateCw className="h-3 w-3" />
        {t('dashboard.widgets.ashareShared.retry')}
      </button>
    </div>
  );
}

export interface AshareComboRiskViewProps {
  comboRisk: AshareComboRisk | null;
  /** The watchlist symbols the read was made for, in request order. */
  symbols: readonly string[];
  weightMode: AshareComboRiskWeightMode;
  weights: Record<string, number>;
  onWeightModeChange: (mode: AshareComboRiskWeightMode) => void;
  onWeightChange: (symbol: string, value: number | null) => void;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  asOf: number | null;
  refetch: () => void;
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareComboRiskView({
  comboRisk,
  symbols,
  weightMode,
  weights,
  onWeightModeChange,
  onWeightChange,
  loading,
  error,
  stale,
  asOf,
  refetch,
}: AshareComboRiskViewProps) {
  const { t } = useTranslation();
  const locale = useLocale();
  const items = comboRisk?.items ?? [];
  const state = ashareViewState({ loading, error, count: items.length });
  const insufficiency = state === 'error' ? insufficiencyOf(error) : null;
  const ready = state === 'ready' && comboRisk !== null;
  const blankWatchlist = symbols.length === 0;

  const portfolio = comboRisk?.portfolio;
  const concentration = comboRisk?.concentration;
  const matrix = comboRisk?.matrix;

  return (
    <div
      className="h-full flex flex-col gap-1.5"
      data-testid={ready ? 'ashare-combo-risk' : undefined}
    >
      <div className="flex items-center justify-between gap-2">
        <div
          className="flex items-center gap-0.5"
          role="tablist"
          aria-label={t('dashboard.widgets.ashareComboRisk.weightMode.label')}
        >
          {WEIGHT_MODES.map((tab) => {
            const active = tab.mode === weightMode;
            return (
              <button
                key={tab.mode}
                type="button"
                role="tab"
                aria-selected={active}
                onClick={() => onWeightModeChange(tab.mode)}
                className={cn(
                  'px-1.5 py-0.5 rounded text-[0.6875rem] widget-drag-cancel tap-target',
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
        <AshareAsOf asOf={comboRisk?.asOf ?? asOf} stale={stale} />
      </div>

      {/*
       * The split editor stays mounted while a new weighting is being read:
       * editing a weight re-keys the query, and swapping the whole body for a
       * skeleton would unmount the field the reader is typing into (or strand
       * them on an error with no way back to equal weights). Only the result
       * region changes state.
       */}
      {weightMode === 'custom' ? (
        <div className="flex flex-col gap-1" data-testid="ashare-combo-risk-weights">
          <div className="grid grid-cols-2 gap-1">
            {symbols.map((symbol) => {
              const configured = weights[symbol];
              const value =
                typeof configured === 'number' && Number.isFinite(configured) ? String(configured) : '';
              return (
                <label key={symbol} className="flex items-center gap-1 min-w-0" title={symbol}>
                  <span
                    className="dashboard-mono text-[0.5625rem] truncate"
                    style={{ color: 'var(--color-text-tertiary)' }}
                  >
                    {shortSymbol(symbol)}
                  </span>
                  <input
                    type="number"
                    min={0}
                    step={0.1}
                    value={value}
                    aria-label={`${t('dashboard.widgets.ashareComboRisk.weight')} ${symbol}`}
                    onChange={(event) => {
                      const raw = event.target.value;
                      const parsed = Number(raw);
                      onWeightChange(symbol, raw === '' || Number.isNaN(parsed) ? null : Math.max(0, parsed));
                    }}
                    className="w-12 rounded px-1 py-0.5 dashboard-mono text-[0.625rem] widget-drag-cancel tap-target"
                    style={{
                      color: 'var(--color-text-primary)',
                      backgroundColor: 'var(--color-bg-input)',
                      border: '1px solid var(--color-border-muted)',
                    }}
                  />
                </label>
              );
            })}
          </div>
          <span className="text-[0.5625rem]" style={{ color: 'var(--color-text-tertiary)' }}>
            {t('dashboard.widgets.ashareComboRisk.weightsHint')}
          </span>
        </div>
      ) : null}

      <div className="dash-scroll flex flex-col gap-2">
        {insufficiency ? (
          <InsufficientHistoryPanel
            available={insufficiency.available}
            minimum={insufficiency.minimum}
            onRetry={refetch}
          />
        ) : !ready || !portfolio || !concentration || !matrix ? (
          <AshareStatePanel
            state={state}
            onRetry={refetch}
            emptyIcon={<Grid3x3 className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
            emptyTitle={t('dashboard.widgets.ashareComboRisk.empty')}
            emptyHint={t(
              blankWatchlist
                ? 'dashboard.widgets.ashareComboRisk.emptyHint'
                : 'dashboard.widgets.ashareComboRisk.waiting',
            )}
          />
        ) : (
          <>
            <div className="grid grid-cols-3 gap-1">
              <MetricCard
                label={t('dashboard.widgets.ashareComboRisk.metrics.volatility')}
                value={percentOf(portfolio.volatility, locale)}
              />
              <MetricCard
                label={t('dashboard.widgets.ashareComboRisk.metrics.maxDrawdown')}
                value={percentOf(portfolio.maxDrawdown, locale)}
                tone={moveTone(portfolio.maxDrawdown)}
              />
              <MetricCard
                label={t('dashboard.widgets.ashareComboRisk.metrics.sharpe')}
                value={figureOf(portfolio.sharpe, locale)}
              />
              <MetricCard
                label={t('dashboard.widgets.ashareComboRisk.metrics.beta')}
                value={figureOf(portfolio.beta, locale)}
              />
              <MetricCard
                label={t('dashboard.widgets.ashareComboRisk.top1')}
                value={percentOf(concentration.top1, locale)}
              />
              <MetricCard
                label={t('dashboard.widgets.ashareComboRisk.hhi')}
                value={concentration.hhi === null ? DASH : grouped(concentration.hhi, locale)}
              />
            </div>

            <section className="flex flex-col gap-1">
              <span
                className="text-[0.625rem] uppercase tracking-[0.14em]"
                style={{ color: 'var(--color-text-tertiary)' }}
              >
                {t('dashboard.widgets.ashareComboRisk.correlation')}
              </span>
              {matrix.symbols.length > 0 && matrix.corr.length > 0 ? (
                <CorrelationMatrix matrix={matrix} />
              ) : (
                <div
                  className="text-[0.6875rem]"
                  style={{ color: 'var(--color-text-tertiary)' }}
                  data-testid="ashare-combo-risk-no-data"
                >
                  {t('dashboard.widgets.ashareComboRisk.noData')}
                </div>
              )}
            </section>
          </>
        )}
      </div>
    </div>
  );
}

function AshareComboRiskWidget({ instance, updateConfig }: WidgetRenderProps<ComboRiskConfig>) {
  const { t } = useTranslation();
  const marketEnabled = useFeatureEnabled('market');
  const { watchlist } = useDashboardContext();
  const symbols = useMemo(() => normalizeSymbols(watchlist.rows), [watchlist.rows]);
  const weightMode: AshareComboRiskWeightMode =
    instance.config?.weightMode === 'custom' ? 'custom' : 'equal';
  const weights = instance.config?.weights ?? {};
  const days =
    typeof instance.config?.days === 'number' && instance.config.days > 0
      ? instance.config.days
      : DEFAULT_DAYS;

  // The endpoint takes the split in watchlist order; a custom mode whose
  // figures sum to zero is no split at all, so it reads as equal weights.
  const requestWeights = useMemo(() => {
    if (weightMode !== 'custom') return null;
    const values = symbols.map((symbol) => {
      const value = weights[symbol];
      return typeof value === 'number' && Number.isFinite(value) && value > 0 ? value : 0;
    });
    return values.reduce((sum, value) => sum + value, 0) > 0 ? values : null;
  }, [weightMode, symbols, weights]);

  const comboRisk = useAshareComboRisk(symbols, requestWeights, days);

  // With no symbols the combo read is disabled, so the watchlist's own
  // membership read is the only thing that can say "loading" or "failed";
  // retrying from that state must ask it again, not the inert combo query.
  const watchlistPending = symbols.length === 0 && watchlist.loading;
  const watchlistFailed = symbols.length === 0 && !watchlist.loading && !watchlist.loaded;
  const watchlistError = useMemo(
    () =>
      watchlistFailed
        ? new Error(t('dashboard.widgets.ashareComboRisk.watchlistUnavailable'))
        : null,
    [watchlistFailed, t],
  );
  const refetch = () => {
    if (symbols.length === 0) void watchlist.fetchWatchlist();
    else comboRisk.refetch();
  };

  if (!marketEnabled) {
    return <FeatureOff hint={t('dashboard.widgets.ashareComboRisk.notEnabled')} />;
  }
  return (
    <AshareComboRiskView
      comboRisk={comboRisk.comboRisk}
      symbols={symbols}
      weightMode={weightMode}
      weights={weights}
      onWeightModeChange={(mode) => updateConfig({ weightMode: mode })}
      onWeightChange={(symbol, value) => {
        const next = { ...weights };
        if (value === null) delete next[symbol];
        else next[symbol] = value;
        updateConfig({ weights: next });
      }}
      loading={comboRisk.loading || watchlistPending}
      error={comboRisk.error ?? watchlistError}
      stale={comboRisk.stale}
      asOf={comboRisk.asOf}
      refetch={refetch}
    />
  );
}

registerWidget<ComboRiskConfig>({
  type: 'ashare.comboRisk',
  titleKey: 'dashboard.widgets.ashareComboRisk.title',
  descriptionKey: 'dashboard.widgets.ashareComboRisk.description',
  category: 'markets',
  icon: Grid3x3,
  component: AshareComboRiskWidget,
  defaultConfig: { weightMode: 'equal', days: DEFAULT_DAYS, weights: {} },
  defaultSize: { w: 6, h: 20 },
  minSize: { w: 4, h: 12 },
  maxSize: { w: 12, h: 30 },
});

export default AshareComboRiskWidget;
