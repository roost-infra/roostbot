// @vitest-environment jsdom
/**
 * The realtime feed is a capability of its own (`market_ws`), layered on
 * `market`. With either off, the dashboard must not open a WebSocket — the
 * quote layer keeps polling HTTP, which is the whole fallback story.
 *
 * A `market_ws` deployment answers `GET /ws/v1/market-data/status`
 * (`{enabled}`) for ops, but the hook no longer preflights it: a refused
 * handshake is handled by the reconnect/back-off path, so no HTTP probe is
 * expected here.
 */
import '@/test/domEnv';
import React from 'react';
import { describe, it, expect, vi, afterEach } from 'vitest';
import { renderHook, waitFor } from '@testing-library/react';
import { QueryClientProvider } from '@tanstack/react-query';
import { createTestQueryClient, seedFeatures } from '@/test/utils';
import useMarketDataWS from '../useMarketDataWS';

vi.mock('@/lib/authToken', async (importOriginal) => ({
  ...(await importOriginal<object>()),
  getAccessToken: async () => null,
}));

class FakeWebSocket {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  static constructed = 0;
  static last: FakeWebSocket | null = null;
  readyState = 0;
  onopen: (() => void) | null = null;
  onmessage: ((e: MessageEvent) => void) | null = null;
  onclose: ((e: { code: number; reason: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(public url: string) {
    FakeWebSocket.constructed += 1;
    FakeWebSocket.last = this;
  }
  send() {}
  close() {
    this.readyState = 3;
  }
}

function renderWs(enabledFlags: string[]) {
  const client = seedFeatures(createTestQueryClient(), enabledFlags);
  const wrapper = ({ children }: { children: React.ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
  return renderHook(() => useMarketDataWS(), { wrapper });
}

describe('useMarketDataWS feature gate', () => {
  afterEach(() => {
    FakeWebSocket.constructed = 0;
    FakeWebSocket.last = null;
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('market off: no socket and no HTTP probe are made', async () => {
    vi.stubGlobal('WebSocket', FakeWebSocket);
    const fetchSpy = vi.fn();
    vi.stubGlobal('fetch', fetchSpy);
    vi.spyOn(console, 'info').mockImplementation(() => {});

    const { result } = renderWs([]);
    await new Promise((resolve) => setTimeout(resolve, 30));

    expect(fetchSpy).not.toHaveBeenCalled();
    expect(FakeWebSocket.constructed).toBe(0);
    expect(result.current.connectionStatus).toBe('disabled');
    expect(result.current.ginlixDataEnabled).toBe(false);
  });

  it('market_ws off: the REST market flag alone does not open the socket', async () => {
    vi.stubGlobal('WebSocket', FakeWebSocket);
    const fetchSpy = vi.fn();
    vi.stubGlobal('fetch', fetchSpy);
    vi.spyOn(console, 'info').mockImplementation(() => {});

    const { result } = renderWs(['market']);
    await new Promise((resolve) => setTimeout(resolve, 30));

    expect(fetchSpy).not.toHaveBeenCalled();
    expect(FakeWebSocket.constructed).toBe(0);
    expect(result.current.connectionStatus).toBe('disabled');
  });

  it('both flags on: the socket opens on the push endpoint without a preflight', async () => {
    vi.stubGlobal('WebSocket', FakeWebSocket);
    const fetchSpy = vi.fn();
    vi.stubGlobal('fetch', fetchSpy);
    vi.spyOn(console, 'info').mockImplementation(() => {});

    renderWs(['market', 'market_ws']);

    await waitFor(() => expect(FakeWebSocket.constructed).toBe(1));
    expect(FakeWebSocket.last!.url).toContain('/ws/v1/market-data/stock');
    expect(fetchSpy).not.toHaveBeenCalled();
  });
});
