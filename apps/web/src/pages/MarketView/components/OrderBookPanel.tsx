/**
 * Five-level depth for the selected symbol.
 *
 * The WS `snapshot` / `tick` frames already carry `bids` / `asks` (see
 * docs/design/market-streaming.md §9), so this panel consumes those and does
 * not ask the backend for a depth endpoint or a new frame field. When the
 * socket is off, or the source has no depth, the page's polled snapshot is the
 * fallback. The provider sends at most five levels; the panel says so rather
 * than inventing a ten-level book.
 */
import { useTranslation } from 'react-i18next';
import { useLocale } from '@/hooks/useLocale';
import { clockTime, compactNumber } from '@/lib/format';
import { formatMoney } from '@/lib/bars';
import type { OrderBookLevel } from '@/types/market';
import { maxLevelVolume, spreadOf, type OrderBook } from '../utils/orderBook';

function asDate(asOf: number | string | null): Date | null {
  if (asOf == null || asOf === '') return null;
  const date = new Date(asOf);
  return Number.isNaN(date.getTime()) ? null : date;
}

function DepthRow({
  level,
  side,
  maxVolume,
  currency,
  locale,
}: {
  level: OrderBookLevel;
  side: 'bid' | 'ask';
  maxVolume: number;
  currency: string | null;
  locale: string;
}) {
  const width = maxVolume > 0 ? Math.max(2, (level.volume / maxVolume) * 100) : 0;
  return (
    <div className={`flow-depth-row flow-depth-row--${side}`}>
      <span className="flow-depth-price">{formatMoney(level.price, currency, locale, { upTo: 4 })}</span>
      <span className="flow-depth-volume">{compactNumber(level.volume, locale)}</span>
      <span className="flow-depth-bar-cell" aria-hidden="true">
        <span className="flow-depth-bar" style={{ width: `${width}%` }} />
      </span>
    </div>
  );
}

export interface OrderBookPanelProps {
  book: OrderBook | null;
  /** Price snapshot time (Unix ms / RFC 3339) when the polled row is the source. */
  asOf: number | string | null;
  stale: boolean;
  currency: string | null;
}

export function OrderBookPanel({ book, asOf, stale, currency }: OrderBookPanelProps) {
  const { t } = useTranslation();
  const locale = useLocale();
  const date = asDate(asOf);
  const spread = spreadOf(book);
  const max = maxLevelVolume(book);
  const empty = !book || (book.bids.length === 0 && book.asks.length === 0);

  return (
    <div className="flow-panel" data-testid="market-order-book">
      <div className="flow-panel-head">
        <span className="flow-panel-title">{t('marketView.flow.book')}</span>
        <span className="flow-panel-hint">{t('marketView.flow.depthHint')}</span>
        {stale ? <span className="flow-tag">{t('marketView.flow.stale')}</span> : null}
        {date ? (
          <span className="flow-panel-asof">{t('marketView.flow.asOf', { time: clockTime(date, locale) })}</span>
        ) : null}
      </div>

      {empty ? (
        <p className="flow-panel-empty">{t('marketView.flow.depthEmpty')}</p>
      ) : (
        <div className="flow-book">
          <div className="flow-book-head">
            <span>{t('marketView.flow.price')}</span>
            <span>{t('marketView.flow.volume')}</span>
            <span aria-hidden="true" />
          </div>
          <div className="flow-book-side flow-book-side--ask">
            {[...book.asks].reverse().map((level, index) => (
              <DepthRow
                key={`ask-${index}`}
                level={level}
                side="ask"
                maxVolume={max}
                currency={currency}
                locale={locale}
              />
            ))}
          </div>
          <div className="flow-book-spread">
            <span>{t('marketView.flow.spread')}</span>
            <span className="flow-book-spread-value">
              {spread != null ? formatMoney(spread, currency, locale, { upTo: 4 }) : '—'}
            </span>
          </div>
          <div className="flow-book-side flow-book-side--bid">
            {book.bids.map((level, index) => (
              <DepthRow
                key={`bid-${index}`}
                level={level}
                side="bid"
                maxVolume={max}
                currency={currency}
                locale={locale}
              />
            ))}
          </div>
        </div>
      )}
    </div>
  );
}
