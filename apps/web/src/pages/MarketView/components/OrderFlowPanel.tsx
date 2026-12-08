/**
 * Buy/sell volume by price — the footprint's "who won each level" reading,
 * plus the total bar that is the session's volume profile.
 *
 * It consumes exactly the tape's filtered trades (the threshold lives in the
 * dock and is shared with the tape), so the chart and the tape can never
 * disagree about what happened.
 */
import { useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import { useLocale } from '@/hooks/useLocale';
import { compactNumber } from '@/lib/format';
import { formatMoney } from '@/lib/bars';
import type { MarketTick } from '../utils/api';
import {
  aggregateOrderFlow,
  filterTicksByAmount,
  maxFlowVolume,
  volumeInUnit,
} from '../utils/orderFlow';
import { FlowThresholdInput } from './FlowThresholdInput';

export interface OrderFlowPanelProps {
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

export function OrderFlowPanel({
  ticks,
  volumeUnit,
  currency,
  minAmount,
  onMinAmountChange,
  loading,
  error,
  stale,
  refetch,
}: OrderFlowPanelProps) {
  const { t } = useTranslation();
  const locale = useLocale();
  const visible = useMemo(
    () => filterTicksByAmount(ticks, minAmount, volumeUnit),
    [ticks, minAmount, volumeUnit],
  );
  const buckets = useMemo(
    () => aggregateOrderFlow(visible, volumeUnit).slice().reverse(),
    [visible, volumeUnit],
  );
  const max = maxFlowVolume(buckets);
  // Ticks already arrive in the venue's unit; the buckets are shares, so print
  // them back in `volume_unit` before labelling them.
  const shownVolume = visible.reduce((sum, tick) => sum + tick.volume, 0);

  return (
    <div className="flow-panel" data-testid="market-order-flow">
      <div className="flow-panel-head">
        <span className="flow-panel-title">{t('marketView.flow.flow')}</span>
        <FlowThresholdInput minAmount={minAmount} onMinAmountChange={onMinAmountChange} />
        <span className="flow-panel-hint">
          {t('marketView.flow.flowHint')} · {t('marketView.flow.shown', { shown: visible.length, total: ticks.length })}
        </span>
        {stale ? <span className="flow-tag">{t('marketView.flow.stale')}</span> : null}
        <button type="button" className="flow-retry" onClick={refetch}>
          {t('marketView.flow.retry')}
        </button>
      </div>

      {loading && ticks.length === 0 ? (
        <p className="flow-panel-empty">{t('marketView.flow.loading')}</p>
      ) : error && ticks.length === 0 ? (
        <p className="flow-panel-empty">{t('marketView.flow.flowFailed')}</p>
      ) : buckets.length === 0 ? (
        <p className="flow-panel-empty">
          {ticks.length === 0 ? t('marketView.flow.flowEmpty') : t('marketView.flow.noBigOrders')}
        </p>
      ) : (
        <div className="flow-profile">
          <div className="flow-profile-head">
            <span>{t('marketView.flow.price')}</span>
            <span>{t('marketView.flow.sell')}</span>
            <span>{t('marketView.flow.buy')}</span>
            <span>{t('marketView.flow.volume')}</span>
          </div>
          <div className="flow-profile-body">
            {buckets.map((bucket) => {
              const sellWidth = max > 0 ? Math.max(0, (bucket.sell / max) * 100) : 0;
              const buyWidth = max > 0 ? Math.max(0, (bucket.buy / max) * 100) : 0;
              return (
                <div key={bucket.price} className="flow-profile-row">
                  <span className="flow-profile-price">
                    {formatMoney(bucket.price, currency, locale, { upTo: 4 })}
                  </span>
                  <span className="flow-profile-side flow-profile-side--sell">
                    <span className="flow-bar flow-bar--sell" style={{ width: `${sellWidth}%` }} />
                  </span>
                  <span className="flow-profile-side flow-profile-side--buy">
                    <span className="flow-bar flow-bar--buy" style={{ width: `${buyWidth}%` }} />
                  </span>
                  <span className="flow-profile-total">
                    {compactNumber(volumeInUnit(bucket.total, volumeUnit), locale)}
                  </span>
                </div>
              );
            })}
          </div>
          <div className="flow-profile-foot">
            {t('marketView.flow.volumeTotal')}: {compactNumber(shownVolume, locale)}{' '}
            {volumeUnit === 'lot' ? t('marketView.flow.lot') : t('marketView.flow.share')}
          </div>
        </div>
      )}
    </div>
  );
}
