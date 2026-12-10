/**
 * The market depth dock: book from the polled snapshot (the WS path is pinned
 * in useMarketDataWS.test), tape + flow over one shared big-order threshold,
 * and the backend indicator panel. The hooks are mocked here so the tests
 * exercise the dock/panels, not the data layer.
 */
import { afterEach, describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/react';
import type { SnapshotData } from '@/types/market';
import { MarketFlowDock } from '../MarketFlowDock';

const ws = vi.hoisted(() => ({
  connectionStatus: 'connected',
  orderBooks: new Map<string, unknown>(),
}));

const tape = vi.hoisted(() => ({
  refetch: vi.fn(),
  stale: false,
  ticks: [
    {
      time: Date.UTC(2026, 10, 29, 1, 32, 5),
      time_iso: '2026-11-29T09:32:05+08:00',
      price: 1472.36,
      volume: 3,
      side: 'buy',
    },
    {
      time: Date.UTC(2026, 10, 29, 1, 32, 4),
      time_iso: '2026-11-29T09:32:04+08:00',
      price: 1472.3,
      volume: 200,
      side: 'sell',
    },
  ],
}));

const indicators = vi.hoisted(() => ({
  refetch: vi.fn(),
  data: {
    symbol: '600519.SH',
    period: '1day',
    as_of: '2026-11-29T01:31:02Z',
    bars: [],
    indicators: {
      MA: { ma5: [1500] },
      EMA: { ema12: [1490] },
      MACD: { dif: [1.2], dea: [0.8], hist: [0.4] },
      KDJ: { k: [50], d: [45], j: [55] },
      RSI: { rsi6: [45], rsi12: [48], rsi24: [50] },
      BOLL: { upper: [1510], mid: [1500], lower: [1490] },
      ATR: { atr14: [12.3] },
    },
  },
}));

vi.mock('../../contexts/MarketDataWSContext', () => ({
  useMarketDataWSContext: () => ({
    prices: new Map(),
    orderBooks: ws.orderBooks,
    connectionStatus: ws.connectionStatus,
    dataLevel: null,
    ginlixDataEnabled: true,
    subscribe: vi.fn(),
    unsubscribe: vi.fn(),
  }),
}));

vi.mock('../../hooks/useMarketTicks', () => ({
  useMarketTicks: () => ({
    ticks: tape.ticks,
    asOf: null,
    volumeUnit: 'lot',
    loading: false,
    error: null,
    stale: tape.stale,
    refetch: tape.refetch,
  }),
}));

vi.mock('../../hooks/useMarketIndicators', () => ({
  useMarketIndicators: () => ({
    data: indicators.data,
    stale: false,
    loading: false,
    error: null,
    refetch: indicators.refetch,
  }),
}));

const SNAPSHOT = {
  symbol: '600519.SH',
  currency: 'CNY',
  price: 1472.36,
  as_of: Date.UTC(2026, 10, 29, 1, 31, 2),
  bids: [
    { price: 1472.3, volume: 12 },
    { price: 1472.2, volume: 20 },
  ],
  asks: [
    { price: 1472.4, volume: 8 },
    { price: 1472.5, volume: 16 },
  ],
} as SnapshotData;

afterEach(() => {
  ws.orderBooks.clear();
  tape.stale = false;
});

describe('MarketFlowDock', () => {
  it('draws the order book from the polled snapshot when the socket has no depth', () => {
    const { container } = render(<MarketFlowDock symbol="600519.SH" snapshot={SNAPSHOT} />);
    expect(screen.getByTestId('market-order-book')).toBeInTheDocument();
    expect(container.querySelectorAll('.flow-depth-row')).toHaveLength(4);
    expect(screen.getByText('Spread')).toBeInTheDocument();
  });

  it('prefers the socket book when it has one', () => {
    ws.orderBooks.set('600519.SH', {
      bids: [{ price: 1473, volume: 1 }],
      asks: [{ price: 1474, volume: 2 }],
    });
    const { container } = render(<MarketFlowDock symbol="600519.SH" snapshot={SNAPSHOT} />);
    expect(container.querySelectorAll('.flow-depth-row')).toHaveLength(2);
  });

  it('lists the tape with its sides', () => {
    render(<MarketFlowDock symbol="600519.SH" snapshot={SNAPSHOT} />);
    fireEvent.click(screen.getByRole('tab', { name: /ticks/i }));
    expect(screen.getByTestId('market-tick-tape')).toBeInTheDocument();
    expect(screen.getAllByText('Buy').length).toBeGreaterThan(0);
    expect(screen.getAllByText('Sell').length).toBeGreaterThan(0);
  });

  it('applies the big-order threshold to the tape', () => {
    const { container } = render(<MarketFlowDock symbol="600519.SH" snapshot={SNAPSHOT} />);
    fireEvent.click(screen.getByRole('tab', { name: /ticks/i }));
    expect(container.querySelectorAll('.flow-tape-row')).toHaveLength(2);
    fireEvent.change(screen.getByLabelText(/minimum trade amount/i), {
      target: { value: '1000000' },
    });
    expect(container.querySelectorAll('.flow-tape-row')).toHaveLength(1);
  });

  it('aggregates the same filtered trades into the order flow', () => {
    const { container } = render(<MarketFlowDock symbol="600519.SH" snapshot={SNAPSHOT} />);
    fireEvent.click(screen.getByRole('tab', { name: /ticks/i }));
    fireEvent.change(screen.getByLabelText(/minimum trade amount/i), {
      target: { value: '1000000' },
    });
    fireEvent.click(screen.getByRole('tab', { name: /order flow/i }));
    expect(screen.getByTestId('market-order-flow')).toBeInTheDocument();
    expect(container.querySelectorAll('.flow-profile-row')).toHaveLength(1);
  });

  it('adjusts the threshold from the order-flow tab itself', () => {
    const { container } = render(<MarketFlowDock symbol="600519.SH" snapshot={SNAPSHOT} />);
    fireEvent.click(screen.getByRole('tab', { name: /order flow/i }));
    expect(container.querySelectorAll('.flow-profile-row')).toHaveLength(2);

    fireEvent.change(screen.getByLabelText(/minimum trade amount/i), {
      target: { value: '1000000' },
    });
    expect(container.querySelectorAll('.flow-profile-row')).toHaveLength(1);
  });

  it('prints flow totals in the unit the footer names', () => {
    const { container } = render(<MarketFlowDock symbol="600519.SH" snapshot={SNAPSHOT} />);
    fireEvent.click(screen.getByRole('tab', { name: /order flow/i }));

    // Highest price first: 3 lots here, 200 lots on the next level. The
    // aggregate works in shares; showing 300 / 20K beside "lot" would be 100×.
    const rows = [...container.querySelectorAll('.flow-profile-row')];
    expect(rows).toHaveLength(2);
    expect(rows[0].querySelector('.flow-profile-total')?.textContent).toBe('3');
    expect(rows[1].querySelector('.flow-profile-total')?.textContent).toBe('200');
    expect(container.querySelector('.flow-profile-foot')?.textContent).toContain('203 lot');
  });

  it('marks a stale cached tape without hiding it', () => {
    tape.stale = true;
    const { container } = render(<MarketFlowDock symbol="600519.SH" snapshot={SNAPSHOT} />);
    fireEvent.click(screen.getByRole('tab', { name: /ticks/i }));
    expect(screen.getByText('Stale')).toBeInTheDocument();
    expect(container.querySelectorAll('.flow-tape-row')).toHaveLength(2);
  });

  it('shows the backend indicator series and switches period', () => {
    render(<MarketFlowDock symbol="600519.SH" snapshot={SNAPSHOT} />);
    fireEvent.click(screen.getByRole('tab', { name: /indicators/i }));
    expect(screen.getByTestId('market-indicators')).toBeInTheDocument();
    expect(screen.getByText('MA5')).toBeInTheDocument();
    expect(screen.getAllByText('1,500').length).toBeGreaterThan(0);
    // A single-symbol snapshot does not carry these A-share list fields.
    expect(screen.queryByText(/volume ratio/i)).toBeNull();
    expect(screen.queryByText(/turnover rate/i)).toBeNull();
    const week = screen.getByRole('button', { name: 'Week' });
    fireEvent.click(week);
    expect(week).toHaveAttribute('aria-pressed', 'true');
  });

  it('folds to the header and opens again', () => {
    render(<MarketFlowDock symbol="600519.SH" snapshot={SNAPSHOT} />);
    fireEvent.click(screen.getByLabelText(/collapse market depth/i));
    expect(screen.queryAllByRole('tab')).toHaveLength(0);
    fireEvent.click(screen.getByLabelText(/expand market depth/i));
    expect(screen.getAllByRole('tab')).toHaveLength(4);
  });
});
