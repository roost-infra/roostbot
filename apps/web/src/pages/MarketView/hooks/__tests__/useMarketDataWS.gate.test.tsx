// @vitest-environment jsdom
/**
 * The realtime feed is part of the `market` capability. With it off, the
 * dashboard must not even probe `/ws/v1/market-data/status` (404 today) or open
 * the handshake — the probe counted both.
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
  readyState = 0;
  onopen: (() => void) | null = null;
  onmessage: ((e: MessageEvent) => void) | null = null;
  onclose: ((e: { code: number; reason: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(public url: string) {
    FakeWebSocket.constructed += 1;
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
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('market off: no preflight request and no WebSocket are made', async () => {
    FakeWebSocket.constructed = 0;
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

  it('market on: the preflight and the socket still happen', async () => {
    FakeWebSocket.constructed = 0;
    vi.stubGlobal('WebSocket', FakeWebSocket);
    const fetchSpy = vi.fn(async () => ({ ok: true, json: async () => ({ enabled: true }) }));
    vi.stubGlobal('fetch', fetchSpy);
    vi.spyOn(console, 'info').mockImplementation(() => {});

    renderWs(['market', 'market_ws']);

    await waitFor(() => expect(FakeWebSocket.constructed).toBe(1));
    expect(fetchSpy).toHaveBeenCalledWith(
      expect.stringContaining('/ws/v1/market-data/status'),
      expect.anything(),
    );
  });

  it('market_ws off: the REST market flag alone does not open the socket', async () => {
    FakeWebSocket.constructed = 0;
    vi.stubGlobal('WebSocket', FakeWebSocket);
    const fetchSpy = vi.fn();
    vi.stubGlobal('fetch', fetchSpy);
    vi.spyOn(console, 'info').mockImplementation(() => {});

    const { result } = renderWs(['market']);
    await new Promise((resolve) => setTimeout(resolve, 30));

    expect(fetchSpy).not.toHaveBeenCalled();
    expect(FakeWebSocket.constructed).toBe(0);
    expect(result.current.connectionStatus).toBe('disabled');
    expect(result.current.ginlixDataEnabled).toBe(false);
  });
});
