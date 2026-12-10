// @vitest-environment node
import { describe, expect, it } from 'vitest';
import { maxLevelVolume, parseOrderBook, spreadOf } from '../orderBook';

const level = (price: number, volume: number) => ({ price, volume });

describe('parseOrderBook', () => {
  it('keeps valid levels and sorts bids down / asks up', () => {
    const book = parseOrderBook(
      [level(100.1, 3), level(100.3, 1), level(100.2, 2)],
      [level(100.7, 4), level(100.5, 2), level(100.6, 1)],
    );
    expect(book).not.toBeNull();
    expect(book!.bids.map((entry) => entry.price)).toEqual([100.3, 100.2, 100.1]);
    expect(book!.asks.map((entry) => entry.price)).toEqual([100.5, 100.6, 100.7]);
  });

  it('skips the null slots a missing level leaves', () => {
    const book = parseOrderBook(
      [{ price: null, volume: null }, level(10, 5)],
      [level(11, 4)],
    );
    expect(book!.bids).toEqual([{ price: 10, volume: 5 }]);
  });

  it('returns null when the source sends no depth at all', () => {
    expect(parseOrderBook(null, null)).toBeNull();
    expect(parseOrderBook(undefined, [])).toBeNull();
    expect(parseOrderBook('nope', {})).toBeNull();
  });

  it('keeps a one-sided book (limit-up board)', () => {
    const book = parseOrderBook([level(10, 5)], null);
    expect(book!.bids).toHaveLength(1);
    expect(book!.asks).toEqual([]);
  });

  it('spreads the best ask over the best bid', () => {
    const book = parseOrderBook([level(100, 1)], [level(100.5, 1)]);
    expect(spreadOf(book)).toBeCloseTo(0.5);
    expect(spreadOf(null)).toBeNull();
    expect(spreadOf({ bids: [], asks: [] })).toBeNull();
  });

  it('measures the largest level for depth bars', () => {
    const book = parseOrderBook([level(100, 8)], [level(101, 3)]);
    expect(maxLevelVolume(book)).toBe(8);
    expect(maxLevelVolume(null)).toBe(0);
  });
});
