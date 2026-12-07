/**
 * Order-book depth as the depth panel draws it.
 *
 * The provider sends at most five levels per side (A-shares; US equities and
 * indexes send none), and a level with no rest order arrives as a null slot.
 * The wire order is already best-first, but sorting here makes the panel safe
 * against a source that reorders, and keeps the invariant testable without a
 * DOM.
 */
import type { OrderBookLevel } from '@/types/market';

export interface OrderBook {
  /** Best bid first (descending price). */
  bids: OrderBookLevel[];
  /** Best ask first (ascending price). */
  asks: OrderBookLevel[];
}

function finite(value: unknown): number | null {
  if (typeof value === 'number' && Number.isFinite(value)) return value;
  if (typeof value === 'string' && value.trim() !== '') {
    const parsed = Number(value);
    return Number.isFinite(parsed) ? parsed : null;
  }
  return null;
}

/** Valid levels only; an empty slot (`{price: null, volume: null}`) is skipped. */
function levelsOf(raw: unknown): OrderBookLevel[] {
  if (!Array.isArray(raw)) return [];
  const levels: OrderBookLevel[] = [];
  for (const entry of raw) {
    if (entry == null || typeof entry !== 'object') continue;
    const row = entry as { price?: unknown; volume?: unknown };
    const price = finite(row.price);
    const volume = finite(row.volume);
    if (price === null || volume === null) continue;
    levels.push({ price, volume });
  }
  return levels;
}

/**
 * The two sides of a depth reading, or null when the source sent no depth at
 * all (`bids`/`asks` both null). One valid side with the other empty is kept:
 * a limit-up board has bids only.
 */
export function parseOrderBook(bids: unknown, asks: unknown): OrderBook | null {
  const bidLevels = levelsOf(bids);
  const askLevels = levelsOf(asks);
  if (bidLevels.length === 0 && askLevels.length === 0) return null;
  bidLevels.sort((a, b) => b.price - a.price);
  askLevels.sort((a, b) => a.price - b.price);
  return { bids: bidLevels, asks: askLevels };
}

/** Best ask minus best bid; null unless both sides carry a level. */
export function spreadOf(book: OrderBook | null | undefined): number | null {
  if (!book) return null;
  const bid = book.bids[0]?.price;
  const ask = book.asks[0]?.price;
  if (bid == null || ask == null || !Number.isFinite(bid) || !Number.isFinite(ask)) return null;
  return ask - bid;
}

/** The largest level volume across both sides, for drawing depth bars. */
export function maxLevelVolume(book: OrderBook | null | undefined): number {
  if (!book) return 0;
  let max = 0;
  for (const level of [...book.bids, ...book.asks]) {
    if (level.volume > max) max = level.volume;
  }
  return max;
}
