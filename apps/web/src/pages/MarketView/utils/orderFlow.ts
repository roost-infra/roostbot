/**
 * Order flow from the tape: buy/sell volume grouped by price, and the amount
 * filter the tape and the flow panel share.
 *
 * Pure and unit-tested: the panel and the tape must read the same trades, so
 * the filter lives here rather than in either component. Volume is normalized
 * to shares (an A-share lot is 100 shares) so a lot-quoted venue and a
 * share-quoted one produce the same profile shape.
 */
import type { MarketTick } from './api';

export type TickSide = 'buy' | 'sell' | 'neutral';

export interface OrderFlowBucket {
  /** The bucket's price level (rounded to the chosen step). */
  price: number;
  /** Volume traded at this level, in shares. */
  buy: number;
  sell: number;
  neutral: number;
  total: number;
}

/** A trade's notional in the quote currency; one lot is 100 shares. */
export function tickAmount(tick: MarketTick, volumeUnit: string): number {
  const shares = volumeUnit === 'lot' ? tick.volume * 100 : tick.volume;
  return tick.price * shares;
}

/**
 * A shares-normalized volume back in the venue's own unit. The profile
 * aggregates in shares (so lot- and share-quoted venues scale alike), but the
 * panel prints figures beside the `volume_unit` label: showing the share count
 * as "lots" would overstate an A-share tape by 100×.
 */
export function volumeInUnit(shares: number, volumeUnit: string): number {
  return volumeUnit === 'lot' ? shares / 100 : shares;
}

/** Trades at or above `minAmount`; a non-positive threshold keeps every trade. */
export function filterTicksByAmount(
  ticks: readonly MarketTick[],
  minAmount: number,
  volumeUnit: string,
): MarketTick[] {
  if (!(minAmount > 0)) return [...ticks];
  return ticks.filter((tick) => tickAmount(tick, volumeUnit) >= minAmount);
}

/**
 * Price steps, coarse to fine from the caller's point of view: the first one
 * that keeps the day inside `maxBuckets` is used. Two decimals is the finest
 * equity tick here, so the list starts there.
 */
const PRICE_STEPS = [
  0.01, 0.02, 0.05, 0.1, 0.2, 0.5,
  1, 2, 5, 10, 20, 50, 100, 200, 500, 1000,
];

/** A step that keeps `[min, max]` within `maxBuckets` bins. */
export function choosePriceStep(min: number, max: number, maxBuckets = 24): number {
  if (!(max > min) || maxBuckets <= 0) return PRICE_STEPS[0];
  for (const step of PRICE_STEPS) {
    if ((max - min) / step <= maxBuckets) return step;
  }
  return (max - min) / maxBuckets;
}

function sideOf(tick: MarketTick): TickSide {
  return tick.side === 'buy' || tick.side === 'sell' ? tick.side : 'neutral';
}

/**
 * Buy/sell/neutral volume by price level, ascending by price.
 *
 * A trade without a finite price or a positive volume is dropped: it cannot be
 * placed on the profile, and a zero-volume print carries no flow.
 */
export function aggregateOrderFlow(
  ticks: readonly MarketTick[],
  volumeUnit: string,
  maxBuckets = 24,
): OrderFlowBucket[] {
  const priced = ticks.filter(
    (tick) => Number.isFinite(tick.price) && Number.isFinite(tick.volume) && tick.volume > 0,
  );
  if (priced.length === 0) return [];

  const prices = priced.map((tick) => tick.price);
  const min = Math.min(...prices);
  const max = Math.max(...prices);
  const step = choosePriceStep(min, max, maxBuckets);

  const byPrice = new Map<number, OrderFlowBucket>();
  for (const tick of priced) {
    const price = Number((Math.round(tick.price / step) * step).toFixed(6));
    let bucket = byPrice.get(price);
    if (!bucket) {
      bucket = { price, buy: 0, sell: 0, neutral: 0, total: 0 };
      byPrice.set(price, bucket);
    }
    const shares = volumeUnit === 'lot' ? tick.volume * 100 : tick.volume;
    bucket[sideOf(tick)] += shares;
    bucket.total += shares;
  }

  return Array.from(byPrice.values()).sort((a, b) => a.price - b.price);
}

/** The largest per-side or total figure, for scaling the bars. */
export function maxFlowVolume(buckets: readonly OrderFlowBucket[]): number {
  let max = 0;
  for (const bucket of buckets) {
    max = Math.max(max, bucket.buy, bucket.sell, bucket.neutral, bucket.total);
  }
  return max;
}
