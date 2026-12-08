/**
 * The market page's depth dock: order book, tape, order flow and indicators.
 *
 * Data sources, and why they do not change a protocol:
 * - book: the WS `snapshot` / `tick` frames already carry `bids` / `asks`
 *   (docs/design/market-streaming.md §9); the hook exposes them and the polled
 *   snapshot is the fallback. No frame field is added.
 * - tape / flow: the existing REST `details` endpoint, polled (issue #110's
 *   named fallback). Issue #86 owns the tick frame's OHLC/volume and push
 *   semantics; this dock consumes neither.
 * - indicators: the backend's #104 endpoint, day/week/month.
 *
 * TradingView is not part of this dock: its terms are not confirmed.
 */
import { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Activity, BookOpen, ChevronDown, ChevronUp, LineChart, List } from 'lucide-react';
import type { SnapshotData } from '@/types/market';
import { useMarketDataWSContext } from '../contexts/MarketDataWSContext';
import { useMarketTicks } from '../hooks/useMarketTicks';
import { parseOrderBook } from '../utils/orderBook';
import { OrderBookPanel } from './OrderBookPanel';
import { TickTapePanel } from './TickTapePanel';
import { OrderFlowPanel } from './OrderFlowPanel';
import { MarketIndicatorsPanel } from './MarketIndicatorsPanel';
import './MarketFlowDock.css';

type FlowTab = 'book' | 'ticks' | 'flow' | 'indicators';

const TABS: Array<{ id: FlowTab; labelKey: string; Icon: typeof BookOpen }> = [
  { id: 'book', labelKey: 'marketView.flow.book', Icon: BookOpen },
  { id: 'ticks', labelKey: 'marketView.flow.ticks', Icon: List },
  { id: 'flow', labelKey: 'marketView.flow.flow', Icon: Activity },
  { id: 'indicators', labelKey: 'marketView.flow.indicators', Icon: LineChart },
];

export interface MarketFlowDockProps {
  symbol: string;
  /** The polled snapshot: depth fallback, currency and the volume-ratio read. */
  snapshot: SnapshotData | null;
  /** A phone opens the dock folded; the header still gives every tab a way in. */
  defaultCollapsed?: boolean;
}

export function MarketFlowDock({ symbol, snapshot, defaultCollapsed = false }: MarketFlowDockProps) {
  const { t } = useTranslation();
  const { orderBooks, connectionStatus } = useMarketDataWSContext();
  const [tab, setTab] = useState<FlowTab>('book');
  const [collapsed, setCollapsed] = useState(defaultCollapsed);
  // One threshold for the tape and the footprint, so the two read the same trades.
  const [minAmount, setMinAmount] = useState(0);

  // The hook keys depth by the uppercase spelling it subscribes with; the
  // page may hand us a display spelling.
  const wsBook = orderBooks.get(symbol) ?? orderBooks.get(symbol.toUpperCase()) ?? null;
  const snapshotBook = useMemo(
    () => parseOrderBook(snapshot?.bids, snapshot?.asks),
    [snapshot],
  );
  const book = wsBook ?? snapshotBook;
  const bookStale = !wsBook && connectionStatus !== 'connected';
  const currency = snapshot?.currency ?? null;

  const tapeEnabled = !collapsed && (tab === 'ticks' || tab === 'flow');
  const tape = useMarketTicks(symbol, { enabled: tapeEnabled });

  return (
    <section
      className={`market-flow-dock${collapsed ? ' is-collapsed' : ''}`}
      aria-label={t('marketView.flow.title')}
    >
      <header className="market-flow-head">
        <span className="market-flow-title">{t('marketView.flow.title')}</span>
        {!collapsed && (
          <div className="market-flow-tabs" role="tablist">
            {TABS.map(({ id, labelKey, Icon }) => (
              <button
                key={id}
                type="button"
                role="tab"
                className="market-flow-tab"
                aria-selected={tab === id}
                onClick={() => setTab(id)}
              >
                <Icon size={11} aria-hidden="true" />
                {t(labelKey)}
              </button>
            ))}
          </div>
        )}
        <button
          type="button"
          className="market-flow-collapse"
          aria-expanded={!collapsed}
          aria-label={collapsed ? t('marketView.flow.expand') : t('marketView.flow.collapse')}
          onClick={() => setCollapsed((value) => !value)}
        >
          {collapsed ? <ChevronUp size={13} /> : <ChevronDown size={13} />}
        </button>
      </header>

      {!collapsed && (
        <div className="market-flow-body" role="tabpanel">
          {tab === 'book' && (
            <OrderBookPanel
              book={book}
              asOf={wsBook ? null : snapshot?.as_of ?? null}
              stale={bookStale}
              currency={currency}
            />
          )}
          {tab === 'ticks' && (
            <TickTapePanel
              ticks={tape.ticks}
              volumeUnit={tape.volumeUnit}
              currency={currency}
              minAmount={minAmount}
              onMinAmountChange={setMinAmount}
              loading={tape.loading}
              error={tape.error}
              stale={tape.stale}
              refetch={tape.refetch}
            />
          )}
          {tab === 'flow' && (
            <OrderFlowPanel
              ticks={tape.ticks}
              volumeUnit={tape.volumeUnit}
              currency={currency}
              minAmount={minAmount}
              onMinAmountChange={setMinAmount}
              loading={tape.loading}
              error={tape.error}
              stale={tape.stale}
              refetch={tape.refetch}
            />
          )}
          {tab === 'indicators' && <MarketIndicatorsPanel symbol={symbol} />}
        </div>
      )}
    </section>
  );
}
