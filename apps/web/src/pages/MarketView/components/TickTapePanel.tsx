/**
 * The recent-trades tape, with the big-order threshold the order-flow panel
 * shares.
 *
 * Trades come from the polled `details` endpoint (`useMarketTicks`), not from a
 * new WS frame: issue #86 owns the tick shape and push semantics. The amount
 * filter and the footprint therefore read the same filtered trades.
 */
import { useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import { useLocale } from '@/hooks/useLocale';
import { compactNumber, paddedClockTime } from '@/lib/format';
import { formatMoney } from '@/lib/bars';
import type { MarketTick } from '../utils/api';
import { filterTicksByAmount, tickAmount } from '../utils/orderFlow';

function tickTime(tick: MarketTick, locale: string): string {
  if (typeof tick.time_iso === 'string' && tick.time_iso.length >= 19) return tick.time_iso.slice(11, 19);
  const date = new Date(tick.time);
  return Number.isNaN(date.getTime()) ? '' : paddedClockTime(date, locale);
}

function sideLabel(side: MarketTick['side'], t: (key: string) => string): string {
  if (side === 'buy') return t('marketView.flow.buy');
  if (side === 'sell') return t('marketView.flow.sell');
  return t('marketView.flow.neutral');
}

export interface TickTapePanelProps {
  ticks: readonly MarketTick[];
  volumeUnit: string;
  currency: string | null;
  minAmount: number;
  onMinAmountChange: (value: number) => void;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  refetch: () => void;
}

export function TickTapePanel({
  ticks,
  volumeUnit,
  currency,
  minAmount,
  onMinAmountChange,
  loading,
  error,
  stale,
  refetch,
}: TickTapePanelProps) {
  const { t } = useTranslation();
  const locale = useLocale();
  const visible = useMemo(
    () => filterTicksByAmount(ticks, minAmount, volumeUnit).slice().sort((a, b) => b.time - a.time),
    [ticks, minAmount, volumeUnit],
  );
  const unitLabel = volumeUnit === 'lot' ? t('marketView.flow.lot') : t('marketView.flow.share');

  return (
    <div className="flow-panel" data-testid="market-tick-tape">
      <div className="flow-panel-head">
        <span className="flow-panel-title">{t('marketView.flow.ticks')}</span>
        <label className="flow-threshold">
          <span>{t('marketView.flow.bigOrder')}</span>
          <input
            type="number"
            min={0}
            step={1000}
            inputMode="numeric"
            value={minAmount > 0 ? minAmount : ''}
            placeholder={t('marketView.flow.allOrders')}
            onChange={(event) => {
              const next = Number(event.target.value);
              onMinAmountChange(Number.isFinite(next) && next > 0 ? next : 0);
            }}
            aria-label={t('marketView.flow.bigOrderHint')}
          />
        </label>
        <span className="flow-panel-hint">
          {t('marketView.flow.shown', { shown: visible.length, total: ticks.length })}
        </span>
        {stale ? <span className="flow-tag">{t('marketView.flow.stale')}</span> : null}
        <button type="button" className="flow-retry" onClick={refetch}>
          {t('marketView.flow.retry')}
        </button>
      </div>

      {loading && ticks.length === 0 ? (
        <p className="flow-panel-empty">{t('marketView.flow.loading')}</p>
      ) : error && ticks.length === 0 ? (
        <p className="flow-panel-empty">{t('marketView.flow.ticksFailed')}</p>
      ) : visible.length === 0 ? (
        <p className="flow-panel-empty">
          {ticks.length === 0 ? t('marketView.flow.ticksEmpty') : t('marketView.flow.noBigOrders')}
        </p>
      ) : (
        <div className="flow-tape">
          <div className="flow-tape-head">
            <span>{t('marketView.flow.time')}</span>
            <span>{t('marketView.flow.price')}</span>
            <span>{t('marketView.flow.volume')}</span>
            <span>{t('marketView.flow.amount')}</span>
            <span>{t('marketView.flow.side')}</span>
          </div>
          <div className="flow-tape-body">
            {visible.map((tick, index) => (
              <div
                key={`${tick.time}-${index}`}
                className={`flow-tape-row flow-tape-row--${tick.side ?? 'neutral'}`}
              >
                <span className="flow-tape-time">{tickTime(tick, locale)}</span>
                <span>{formatMoney(tick.price, currency, locale, { upTo: 4 })}</span>
                <span>
                  {compactNumber(tick.volume, locale)} {unitLabel}
                </span>
                <span>{formatMoney(tickAmount(tick, volumeUnit), currency, locale, { compact: true })}</span>
                <span className="flow-tape-side">{sideLabel(tick.side, t)}</span>
              </div>
            ))}
          </div>
        </div>
      )}
    </div>
  );
}
