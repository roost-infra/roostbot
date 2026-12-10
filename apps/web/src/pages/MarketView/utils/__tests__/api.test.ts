// @vitest-environment node
import { beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('@/api/client', () => ({
  api: {
    defaults: { baseURL: '' },
    get: vi.fn(), put: vi.fn(), post: vi.fn(), delete: vi.fn(),
  },
}));

import { api } from '@/api/client';
import { fetchIndicators, fetchTicks } from '../api';

const get = api.get as unknown as ReturnType<typeof vi.fn>;

beforeEach(() => {
  get.mockReset();
});

describe('fetchTicks', () => {
  it('reads the stock details endpoint with a clamped limit', async () => {
    const payload = {
      symbol: '600519.SH',
      as_of: '2026-11-29T09:32:05+08:00',
      count: 1,
      volume_unit: 'lot',
      details: [{ time: 1_764_300_000_000, price: 1472.36, volume: 3, side: 'buy' }],
    };
    get.mockResolvedValue({ data: payload, headers: {} });

    await expect(fetchTicks('600519.sh', 999)).resolves.toEqual({ ...payload, stale: false });
    expect(get).toHaveBeenCalledWith(
      '/api/v1/market-data/details/stocks/600519.SH',
      { params: { limit: 100 }, signal: undefined },
    );
  });

  it('flags a cached tape from the body flag or the Warning header', async () => {
    const payload = {
      symbol: '600519.SH',
      count: 1,
      volume_unit: 'lot',
      details: [{ time: 1_764_300_000_000, price: 1472.36, volume: 3, side: 'buy' }],
    };
    get.mockResolvedValueOnce({ data: { ...payload, stale: true }, headers: {} });
    await expect(fetchTicks('600519.SH')).resolves.toMatchObject({ stale: true });

    get.mockResolvedValueOnce({
      data: payload,
      headers: { warning: '110 - "Response is stale"' },
    });
    await expect(fetchTicks('600519.SH')).resolves.toMatchObject({ stale: true });
  });

  it('uses the indexes route for an index spelling', async () => {
    get.mockResolvedValue({ data: { details: [] } });
    await fetchTicks('^GSPC', 20);
    expect(get).toHaveBeenCalledWith(
      '/api/v1/market-data/details/indexes/%5EGSPC',
      { params: { limit: 20 }, signal: undefined },
    );
  });
});

describe('fetchIndicators', () => {
  it('maps the short-key bars and every requested line group', async () => {
    get.mockResolvedValue({
      data: {
        symbol: '600519.SH',
        period: '1day',
        as_of: '2026-11-29T07:00:00.000Z',
        bars: [
          { t: '2026-11-27', o: 1, h: 2, l: 0.5, c: 1.5, v: 100 },
          { t: '2026-11-28', o: 1.5, h: 3, l: 1, c: 2.5, v: 200 },
        ],
        indicators: {
          MA: { ma5: [null, 2] },
          MACD: { dif: [0.1, 0.2], dea: [0.05, 0.1], hist: [0.05, 0.1] },
          BOLL: { upper: [3, 4], mid: [2, 2.5], lower: [1, 1] },
        },
      },
      headers: { warning: '110 - "Response is stale"' },
    });

    const result = await fetchIndicators('600519.sh', { period: '1day', days: 500 });

    expect(get).toHaveBeenCalledWith(
      '/api/v1/market-data/indicators/600519.SH',
      {
        params: { period: '1day', days: 500, periods: 'MA,EMA,MACD,KDJ,RSI,BOLL,ATR' },
        signal: undefined,
      },
    );
    expect(result.stale).toBe(true);
    expect(result.data.bars[1]).toEqual({
      time: '2026-11-28', open: 1.5, high: 3, low: 1, close: 2.5, volume: 200,
    });
    expect(result.data.indicators.MA.ma5).toEqual([null, 2]);
    expect(result.data.indicators.MACD.hist).toEqual([0.05, 0.1]);
  });

  it('is not stale without the 110 warning and coerces unusable points to null', async () => {
    get.mockResolvedValue({
      data: {
        symbol: 'AAPL',
        period: '1week',
        as_of: null,
        bars: [],
        indicators: { RSI: { rsi6: [1, 'nope', Number.NaN] } },
      },
      headers: {},
    });

    const result = await fetchIndicators('aapl', { period: '1week' });
    expect(result.stale).toBe(false);
    expect(result.data.symbol).toBe('AAPL');
    expect(result.data.period).toBe('1week');
    expect(result.data.indicators.RSI.rsi6).toEqual([1, null, null]);
  });
});
