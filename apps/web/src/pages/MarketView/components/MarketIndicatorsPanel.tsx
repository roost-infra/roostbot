/**
 * The technical-indicator panel, read from the backend's #104 endpoint.
 *
 * The panel deliberately does not recompute MA/MACD/KDJ/RSI on the client:
 * `GET /market-data/indicators/{symbol}` (ADR 0019 §6) is the golden-tested
 * calculation shared with the A-share widgets, and the panel shows its latest
 * aligned values for the chosen period. The endpoint resamples daily bars for
 * week/month; intraday indicators remain the chart's own overlays.
 */
import { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useLocale } from '@/hooks/useLocale';
import { clockTime, createFormatter } from '@/lib/format';
import type { SnapshotData } from '@/types/market';
import type { IndicatorLine, IndicatorPeriod } from '../utils/api';
import { useMarketIndicators } from '../hooks/useMarketIndicators';

const number2 = createFormatter({ maximumFractionDigits: 2 });

const PERIODS: Array<{ id: IndicatorPeriod; key: string }> = [
  { id: '1day', key: 'marketView.flow.day' },
  { id: '1week', key: 'marketView.flow.week' },
  { id: '1month', key: 'marketView.flow.month' },
];

const SECTIONS: Array<{ group: string; lines: Array<[string, string]> }> = [
  { group: 'MA', lines: [['MA5', 'ma5'], ['MA10', 'ma10'], ['MA20', 'ma20'], ['MA60', 'ma60']] },
  { group: 'EMA', lines: [['EMA12', 'ema12'], ['EMA26', 'ema26']] },
  { group: 'MACD', lines: [['DIF', 'dif'], ['DEA', 'dea'], ['HIST', 'hist']] },
  { group: 'KDJ', lines: [['K', 'k'], ['D', 'd'], ['J', 'j']] },
  { group: 'RSI', lines: [['RSI6', 'rsi6'], ['RSI12', 'rsi12'], ['RSI24', 'rsi24']] },
  { group: 'BOLL', lines: [['UPPER', 'upper'], ['MID', 'mid'], ['LOWER', 'lower']] },
  { group: 'ATR', lines: [['ATR14', 'atr14']] },
];

/** The last non-null point of a series; warm-up is null-padded. */
function latest(line: IndicatorLine | undefined): number | null {
  if (!Array.isArray(line)) return null;
  for (let i = line.length - 1; i >= 0; i -= 1) {
    const value = line[i];
    if (typeof value === 'number' && Number.isFinite(value)) return value;
  }
  return null;
}

function snapshotMetric(snapshot: SnapshotData | null, key: string): number | null {
  const value = snapshot?.[key];
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

export interface MarketIndicatorsPanelProps {
  symbol: string;
  snapshot: SnapshotData | null;
}

export function MarketIndicatorsPanel({ symbol, snapshot }: MarketIndicatorsPanelProps) {
  const { t } = useTranslation();
  const locale = useLocale();
  const [period, setPeriod] = useState<IndicatorPeriod>('1day');
  const { data, stale, loading, error, refetch } = useMarketIndicators(symbol, period, { enabled: true });

  const sections = useMemo(
    () =>
      SECTIONS.map((section) => ({
        group: section.group,
        values: section.lines.map(([label, line]) => ({
          label,
          value: latest(data?.indicators?.[section.group]?.[line]),
        })),
      })),
    [data],
  );

  const asOf = data?.as_of ? new Date(data.as_of) : null;
  const asOfValid = asOf && !Number.isNaN(asOf.getTime()) ? asOf : null;
  const volumeRatio = snapshotMetric(snapshot, 'volume_ratio');
  const turnoverRate = snapshotMetric(snapshot, 'turnover_rate');
  const notProvided = t('marketView.flow.notProvided');

  return (
    <div className="flow-panel" data-testid="market-indicators">
      <div className="flow-panel-head">
        <span className="flow-panel-title">{t('marketView.flow.indicators')}</span>
        <div className="flow-periods" role="group" aria-label={t('marketView.flow.period')}>
          {PERIODS.map((entry) => (
            <button
              key={entry.id}
              type="button"
              className="flow-period"
              aria-pressed={period === entry.id}
              onClick={() => setPeriod(entry.id)}
            >
              {t(entry.key)}
            </button>
          ))}
        </div>
        {stale ? <span className="flow-tag">{t('marketView.flow.stale')}</span> : null}
        {asOfValid ? (
          <span className="flow-panel-asof">
            {t('marketView.flow.asOf', { time: clockTime(asOfValid, locale) })}
          </span>
        ) : null}
        <button type="button" className="flow-retry" onClick={refetch}>
          {t('marketView.flow.retry')}
        </button>
      </div>

      {loading && !data ? (
        <p className="flow-panel-empty">{t('marketView.flow.loading')}</p>
      ) : error && !data ? (
        <p className="flow-panel-empty">{t('marketView.flow.indicatorsFailed')}</p>
      ) : (
        <div className="flow-indicators-body">
          <div className="flow-indicator-grid">
            {sections.map((section) => (
              <section key={section.group} className="flow-indicator-group">
                <h3>{section.group}</h3>
                {section.values.map((row) => (
                  <div key={row.label} className="flow-indicator-row">
                    <span className="flow-indicator-label">{row.label}</span>
                    <span className="flow-indicator-value">
                      {row.value != null ? number2(row.value, locale) : '—'}
                    </span>
                  </div>
                ))}
              </section>
            ))}
            <section className="flow-indicator-group">
              <h3>{t('marketView.flow.turnover')}</h3>
              <div className="flow-indicator-row">
                <span className="flow-indicator-label">{t('marketView.flow.volumeRatio')}</span>
                <span className="flow-indicator-value" title={volumeRatio == null ? notProvided : undefined}>
                  {volumeRatio != null ? number2(volumeRatio, locale) : '—'}
                </span>
              </div>
              <div className="flow-indicator-row">
                <span className="flow-indicator-label">{t('marketView.flow.turnoverRate')}</span>
                <span className="flow-indicator-value" title={turnoverRate == null ? notProvided : undefined}>
                  {turnoverRate != null ? `${number2(turnoverRate, locale)}%` : '—'}
                </span>
              </div>
            </section>
          </div>
          <p className="flow-indicator-note">{t('marketView.flow.intradayNote')}</p>
        </div>
      )}
    </div>
  );
}
