// @vitest-environment node
import { describe, expect, it } from 'vitest';
import type { MarketTick } from '../api';
import {
  aggregateOrderFlow,
  choosePriceStep,
  filterTicksByAmount,
  maxFlowVolume,
  tickAmount,
  volumeInUnit,
} from '../orderFlow';

const tick = (over: Partial<MarketTick> = {}): MarketTick => ({
  time: 1_764_300_000_000,
  price: 100,
  volume: 10,
  side: 'buy',
  ...over,
});

describe('tickAmount', () => {
  it('turns an A-share lot into 100 shares', () => {
    expect(tickAmount(tick({ price: 10, volume: 5 }), 'lot')).toBe(5000);
  });

  it('uses the share count as-is for a share-quoted venue', () => {
    expect(tickAmount(tick({ price: 10, volume: 500 }), 'share')).toBe(5000);
  });
});

describe('volumeInUnit', () => {
  it('prints a shares-normalized aggregate back in the venue unit', () => {
    expect(volumeInUnit(20_000, 'lot')).toBe(200);
    expect(volumeInUnit(20_000, 'share')).toBe(20_000);
  });
});

describe('filterTicksByAmount', () => {
  it('keeps trades at or above the threshold and converts lots first', () => {
    const small = tick({ price: 100, volume: 1 }); // 10,000 in lots
    const big = tick({ price: 100, volume: 10 }); // 100,000
    expect(filterTicksByAmount([small, big], 50_000, 'lot')).toEqual([big]);
  });

  it('keeps every trade for a non-positive threshold', () => {
    expect(filterTicksByAmount([tick()], 0, 'share')).toHaveLength(1);
  });
});

describe('aggregateOrderFlow', () => {
  it('aggregates buy / sell / neutral volume by price in shares', () => {
    const buckets = aggregateOrderFlow(
      [
        tick({ price: 10, volume: 2, side: 'buy' }),
        tick({ price: 10, volume: 3, side: 'sell' }),
        tick({ price: 10, volume: 1, side: null }),
        tick({ price: 11, volume: 4, side: 'buy' }),
      ],
      'lot',
    );
    expect(buckets.map((bucket) => bucket.price)).toEqual([10, 11]);
    expect(buckets[0]).toMatchObject({ buy: 200, sell: 300, neutral: 100, total: 600 });
    expect(buckets[1]).toMatchObject({ buy: 400, total: 400 });
  });

  it('drops trades without a price or volume', () => {
    const buckets = aggregateOrderFlow(
      [tick({ volume: 0 }), tick({ price: Number.NaN })],
      'share',
    );
    expect(buckets).toEqual([]);
  });

  it('picks a step that keeps the day inside the bucket budget', () => {
    expect(choosePriceStep(0, 1, 24)).toBe(0.05);
    expect(choosePriceStep(0, 20, 24)).toBe(1);
    expect(choosePriceStep(100, 100, 24)).toBe(0.01);
  });

  it('scales against the largest side or total', () => {
    const buckets = aggregateOrderFlow(
      [tick({ price: 10, volume: 5, side: 'buy' }), tick({ price: 11, volume: 2, side: 'sell' })],
      'share',
    );
    expect(maxFlowVolume(buckets)).toBe(5);
  });
});
