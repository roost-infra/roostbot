// @vitest-environment jsdom
import '@/test/domEnv';
import React from 'react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { renderHook, act } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';

import { queryKeys } from '@/lib/queryKeys';
import type { QuoteRow } from '@/lib/quotes/quoteBatcher';

class FakeWebSocket {
  static CONNECTING = 0; static OPEN = 1; static CLOSING = 2; static CLOSED = 3;
  static last: FakeWebSocket | null = null;
  static constructed = 0;
  readyState = 0;
  sent: string[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((e: MessageEvent) => void) | null = null;
  onclose: ((e: { code: number; reason: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(public url: string) {
    FakeWebSocket.last = this;
    FakeWebSocket.constructed += 1;
    setTimeout(() => { this.readyState = 1; this.onopen?.(); }, 0);
  }
  send(data: string) { this.sent.push(data); }
  close() { this.readyState = 3; this.onclose?.({ code: 1000, reason: '' }); }
  push(obj: unknown) { this.onmessage?.({ data: JSON.stringify(obj) } as MessageEvent); }
}

vi.mock('@/lib/authToken', async (orig) => ({ ...(await orig<object>()), getAccessToken: async () => null }));
// The socket is gated on the flags; this file pins the quote/frame mapping.
vi.mock('@/hooks/useFeatures', () => ({ useFeatureEnabled: () => true }));

import useMarketDataWS from '../useMarketDataWS';

// 2026-11-03 is Eastern Standard Time, so ET is UTC-5.
const et = (h: number, m: number): number => Date.UTC(2026, 10, 3, h + 5, m);

const snapshotFrame = (row: Record<string, unknown> = {}) => ({
  type: 'snapshot',
  market: 'stock',
  as_of: et(12, 0),
  symbols: [{
    symbol: 'AAPL', market: 'us', price: 100, change: 0, change_pct: 0,
    previous_close: 100, open: 99, high: 105, low: 98, volume: 1234,
    as_of: et(11, 30), ...row,
  }],
});

const tickFrame = (fields: Record<string, unknown> = {}) => ({
  type: 'tick',
  symbol: 'AAPL',
  market: 'us',
  price: 110,
  change: 10,
  change_pct: 10,
  previous_close: 100,
  ts: et(12, 0),
  seq: 2,
  ...fields,
});

const ROW = {
  symbol: 'AAPL', price: 100, previous_close: 100, regular_close: 100, open: 99, high: 105, low: 98,
  change: 0, change_percent: 0, as_of: et(11, 30),
} as unknown as QuoteRow;

let qc: QueryClient;
const cachedRow = () => qc.getQueryData(queryKeys.quote.detail('AAPL')) as unknown as Record<string, number>;

async function mountHook() {
  const wrapper = ({ children }: { children: React.ReactNode }) => (
    <QueryClientProvider client={qc}>{children}</QueryClientProvider>
  );
  const hook = renderHook(() => useMarketDataWS(), { wrapper });
  await act(async () => { await vi.advanceTimersByTimeAsync(10); });
  expect(FakeWebSocket.last?.readyState).toBe(1);
  return hook;
}

const push = (frame: unknown) => act(() => { FakeWebSocket.last!.push(frame); });

describe('useMarketDataWS quotes', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(et(12, 0));
    FakeWebSocket.constructed = 0;
    FakeWebSocket.last = null;
    vi.stubGlobal('WebSocket', FakeWebSocket);
    qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    qc.setQueryData(queryKeys.quote.detail('AAPL'), ROW);
    vi.spyOn(console, 'info').mockImplementation(() => {});
    vi.spyOn(console, 'warn').mockImplementation(() => {});
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('takes the first frame as a full snapshot and writes it through', async () => {
    const { result } = await mountHook();
    push(snapshotFrame());

    expect(result.current.prices.get('AAPL')).toMatchObject({
      price: 100, open: 99, high: 105, low: 98, volume: 1234, changePercent: 0,
    });
    expect(cachedRow()).toMatchObject({
      price: 100, last_minute_close: 100, change: 0, change_percent: 0, previous_close: 100, open: 99,
    });
  });

  it('applies ticks on top of the snapshot day figures', async () => {
    const { result } = await mountHook();
    push(snapshotFrame());
    push(tickFrame({ price: 112, change: 12, change_pct: 12 }));

    expect(result.current.prices.get('AAPL')).toMatchObject({
      price: 112, change: 12, changePercent: 12, open: 99, high: 105, low: 98,
    });
    expect(cachedRow()).toMatchObject({
      price: 112, last_minute_close: 112, change: 12, change_percent: expect.closeTo(12), previous_close: 100,
    });
  });

  it('applies day figures carried by a tick even when no snapshot row arrived', async () => {
    const { result } = await mountHook();
    push(tickFrame({
      price: 111, open: 99, high: 112, low: 98,
      volume: 2000, amount: 222000, vwap: 111,
    }));

    // Ticks repeat the day's figures: the header can fill from a tick alone
    // (a reconnect may hand out a placeholder first frame).
    expect(result.current.prices.get('AAPL')).toMatchObject({
      price: 111, open: 99, high: 112, low: 98,
      volume: 2000, amount: 222000, vwap: 111,
    });
  });

  it('updates the day figures from later ticks instead of freezing the snapshot', async () => {
    const { result } = await mountHook();
    push(snapshotFrame());
    push(tickFrame({ price: 112, high: 113, volume: 1500 }));

    expect(result.current.prices.get('AAPL')).toMatchObject({
      price: 112, high: 113, volume: 1500, open: 99, low: 98,
    });
  });

  it('ignores duplicate and out-of-order ticks by seq', async () => {
    const { result } = await mountHook();
    push(tickFrame({ price: 110, seq: 5 }));
    push(tickFrame({ price: 120, seq: 5 })); // duplicate frame
    push(tickFrame({ price: 130, seq: 4 })); // stale frame
    expect(result.current.prices.get('AAPL')?.price).toBe(110);

    push(tickFrame({ price: 140, seq: 6 }));
    expect(result.current.prices.get('AAPL')?.price).toBe(140);
  });

  it('derives the change from previous_close when a tick omits it', async () => {
    const { result } = await mountHook();
    push(tickFrame({ price: 102, change: null, change_pct: null, previous_close: 100 }));
    expect(result.current.prices.get('AAPL')).toMatchObject({
      price: 102, change: 2, changePercent: 2,
    });
  });

  it('places a class-share print under each subscribed spelling', async () => {
    qc.setQueryData(queryKeys.quote.detail('BRK-B'), { ...ROW, symbol: 'BRK-B', previous_close: 490 });
    qc.setQueryData(queryKeys.quote.detail('BRK.B'), { ...ROW, symbol: 'BRK.B', previous_close: 490 });
    const { result } = await mountHook();
    act(() => { result.current.subscribe(['BRK-B', 'BRK.B']); });

    push(tickFrame({ symbol: 'BRK.B', price: 500, change: 10, change_pct: 2, previous_close: 490 }));
    for (const spelling of ['BRK-B', 'BRK.B']) {
      expect(result.current.prices.get(spelling)).toMatchObject({ symbol: spelling, price: 500, change: 10 });
    }
  });

  it('sends subscribe/unsubscribe over the open socket, ref-counted', async () => {
    const { result } = await mountHook();
    act(() => { result.current.subscribe(['aapl']); });
    expect(FakeWebSocket.last!.sent).toEqual([
      JSON.stringify({ action: 'subscribe', symbols: ['AAPL'] }),
    ]);

    // A second consumer of the same symbol does not re-send; the first release
    // does not unsubscribe it either.
    act(() => { result.current.subscribe(['AAPL']); });
    act(() => { result.current.unsubscribe(['AAPL']); });
    expect(FakeWebSocket.last!.sent).toHaveLength(1);
    act(() => { result.current.unsubscribe(['AAPL']); });
    expect(FakeWebSocket.last!.sent[1]).toBe(
      JSON.stringify({ action: 'unsubscribe', symbols: ['AAPL'] }),
    );
  });

  it('answers heartbeats so an idle tab is not dropped', async () => {
    await mountHook();
    push({ type: 'ping', ts: et(12, 0) });
    expect(FakeWebSocket.last!.sent).toEqual([JSON.stringify({ type: 'pong' })]);
  });

  it('drops prints older than five minutes while keepalives keep the socket up', async () => {
    const { result } = await mountHook();
    push(tickFrame());
    expect(result.current.prices.size).toBe(1);
    for (let i = 0; i < 18; i++) {
      await act(async () => { await vi.advanceTimersByTimeAsync(20000); });
      push({ type: 'ping', ts: Date.now() });
    }
    expect(FakeWebSocket.last!.readyState).toBe(1);
    expect(result.current.prices.size).toBe(0);
  });

  it('exposes sorted depth from the snapshot frame', async () => {
    const { result } = await mountHook();
    push(snapshotFrame({
      bids: [{ price: 99.8, volume: 2 }, { price: 99.9, volume: 4 }],
      asks: [{ price: 100.2, volume: 1 }, { price: 100.1, volume: 3 }],
    }));

    expect(result.current.orderBooks.get('AAPL')).toEqual({
      bids: [{ price: 99.9, volume: 4 }, { price: 99.8, volume: 2 }],
      asks: [{ price: 100.1, volume: 3 }, { price: 100.2, volume: 1 }],
    });
  });

  it('replaces depth from every tick and drops it when the source sends none', async () => {
    const { result } = await mountHook();
    push(snapshotFrame({
      bids: [{ price: 99.9, volume: 4 }],
      asks: [{ price: 100.1, volume: 3 }],
    }));
    push(tickFrame({
      seq: 3,
      bids: [{ price: 109.9, volume: 7 }],
      asks: [{ price: 110.1, volume: 2 }],
    }));
    expect(result.current.orderBooks.get('AAPL')).toEqual({
      bids: [{ price: 109.9, volume: 7 }],
      asks: [{ price: 110.1, volume: 2 }],
    });

    push(tickFrame({ seq: 4, bids: null, asks: null }));
    expect(result.current.orderBooks.has('AAPL')).toBe(false);
  });

  it('drops depth on close and on unsubscribe', async () => {
    const { result } = await mountHook();
    act(() => { result.current.subscribe(['AAPL']); });
    push(snapshotFrame({
      bids: [{ price: 99.9, volume: 4 }],
      asks: [{ price: 100.1, volume: 3 }],
    }));
    expect(result.current.orderBooks.size).toBe(1);

    act(() => { FakeWebSocket.last!.close(); });
    expect(result.current.orderBooks.size).toBe(0);

    await act(async () => { await vi.advanceTimersByTimeAsync(2000); });
    push(snapshotFrame({
      bids: [{ price: 99.9, volume: 4 }],
      asks: [{ price: 100.1, volume: 3 }],
    }));
    expect(result.current.orderBooks.size).toBe(1);

    act(() => { result.current.unsubscribe(['AAPL']); });
    expect(result.current.orderBooks.size).toBe(0);
  });
});

describe('useMarketDataWS reconnect', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(et(12, 0));
    FakeWebSocket.constructed = 0;
    FakeWebSocket.last = null;
    vi.stubGlobal('WebSocket', FakeWebSocket);
    qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    qc.setQueryData(queryKeys.quote.detail('AAPL'), ROW);
    vi.spyOn(console, 'info').mockImplementation(() => {});
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('clears stale prints on close, then reconnects with the interest set in the URL', async () => {
    const { result } = await mountHook();
    act(() => { result.current.subscribe(['AAPL']); });
    push(snapshotFrame());
    expect(result.current.prices.size).toBe(1);

    act(() => { FakeWebSocket.last!.close(); });
    expect(result.current.connectionStatus).toBe('reconnecting');
    // 旧连接的打印不能当作新连接的数据。
    expect(result.current.prices.size).toBe(0);

    await act(async () => { await vi.advanceTimersByTimeAsync(2000); });
    expect(FakeWebSocket.constructed).toBe(2);
    expect(FakeWebSocket.last!.url).toContain('/ws/v1/market-data/stock?symbols=AAPL');
    expect(result.current.connectionStatus).toBe('connected');
    // The URL already carries the set; the onopen subscribe keeps it exact.
    expect(FakeWebSocket.last!.sent[0]).toBe(
      JSON.stringify({ action: 'subscribe', symbols: ['AAPL'] }),
    );
  });

  it('accepts a restarted seq counter after reconnecting', async () => {
    const { result } = await mountHook();
    push(tickFrame({ price: 110, seq: 9 }));
    expect(result.current.prices.get('AAPL')?.price).toBe(110);

    act(() => { FakeWebSocket.last!.close(); });
    expect(result.current.prices.size).toBe(0);
    await act(async () => { await vi.advanceTimersByTimeAsync(2000); });

    // Redis restarted → seq starts over; the snapshot is authority, so seq
    // dedupe state must not survive the reconnect.
    push(tickFrame({ price: 120, seq: 1 }));
    expect(result.current.prices.get('AAPL')?.price).toBe(120);
  });

  it('stops reconnecting once the server says the push is unavailable', async () => {
    const { result } = await mountHook();
    push({ type: 'error', code: 'market_ws_unavailable', message: 'no redis' });
    expect(result.current.connectionStatus).toBe('disabled');
    expect(result.current.ginlixDataEnabled).toBe(false);

    act(() => { FakeWebSocket.last!.close(); });
    await act(async () => { await vi.advanceTimersByTimeAsync(60000); });
    // 禁用后不应再重连。
    expect(FakeWebSocket.constructed).toBe(1);
    expect(result.current.connectionStatus).toBe('disabled');
  });
});
