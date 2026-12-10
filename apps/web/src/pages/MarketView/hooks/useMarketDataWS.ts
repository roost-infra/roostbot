/**
 * useMarketDataWS — real-time quotes from the backend WebSocket
 * (`GET /ws/v1/market-data/{market}?symbols=a,b`).
 *
 * Protocol (v1, see docs/design/market-streaming.md):
 *   - server → client: `snapshot` first frame (full quote rows), then `tick`
 *     increments, `ping` heartbeats, and `error` before closing;
 *   - client → server: `{action:'subscribe'|'unsubscribe', symbols}` to change
 *     the interest set, `{type:'pong'}` to answer a heartbeat.
 *
 * The socket is an overlay, not the only source: the quote layer keeps polling
 * HTTP (`useQuotes` / `useStockQuoteModel`), so a socket that is off, refused or
 * disconnected falls back to the polled values without any extra switch. Live
 * prints are written through into the shared quote cache so REST and WS agree.
 *
 * Returns:
 *   prices            Map<symbol, PriceUpdate>
 *   connectionStatus  'connecting' | 'connected' | 'disconnected' | 'reconnecting' | 'disabled'
 *   subscribe(symbols)    subscribe to symbols (ref-counted)
 *   unsubscribe(symbols)  release them
 */
import { useState, useRef, useCallback, useEffect } from 'react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { useQueryClient } from '@tanstack/react-query';
import { getMarketDataWSUrl } from '../utils/api';
import { getAccessToken } from '@/lib/authToken';
import { writeQuoteFromWs } from '@/lib/quotes';
import { timezoneForSymbol, usClassShare } from '@/lib/bars/exchanges';
import { utcMsToChartSec } from '@/lib/utils';
import { parseOrderBook, type OrderBook } from '../utils/orderBook';

// Reconnect parameters
const INITIAL_BACKOFF_MS = 1000;
const MAX_BACKOFF_MS = 30000;
const BACKOFF_MULTIPLIER = 2;
const STALE_TIMEOUT_MS = 45000; // close if no message in 45s (server pings every 20s)
const HIDDEN_CLOSE_DELAY_MS = 60000; // close 60s after page hidden

// A print older than this is no longer live: the socket stays up on
// keepalives after the close, so its being connected says nothing about data.
const TICK_MAX_AGE_MS = 5 * 60000;
const TICK_SWEEP_MS = 30000;

/** What a feature-off hook exposes: no prints, whatever an old socket buffered. */
const EMPTY_PRICES: Map<string, PriceUpdate> = new Map();
/** Depth is part of the same frames; a feature-off surface draws the polled snapshot. */
const EMPTY_ORDER_BOOKS: Map<string, OrderBook> = new Map();

/** The day's figures a quote row carries; ticks repeat them (same source). */
interface SessionFigures {
  open: number | null;
  high: number | null;
  low: number | null;
  volume: number | null;
  amount: number | null;
  vwap: number | null;
}

const NO_FIGURES: SessionFigures = {
  open: null,
  high: null,
  low: null,
  volume: null,
  amount: null,
  vwap: null,
};

export interface BarData {
  time: number;
  open: number;
  high: number;
  low: number;
  close: number;
  volume: number;
}

export interface PriceUpdate {
  symbol: string;
  price: number;
  /** The day's regular-session open, high and low; null until a source states them. */
  open: number | null;
  high: number | null;
  low: number | null;
  close: number;
  volume: number;
  /** Cumulative day turnover; null until a frame states it. */
  amount: number | null;
  /** Volume-weighted average price; null when the feed's units cannot be reconciled. */
  vwap: number | null;
  /** Against the previous close; null when the quote row states none. */
  change: number | null;
  changePercent: number | null;
  timestamp: number;
  barData: BarData;
}

export type ConnectionStatus = 'connecting' | 'connected' | 'disconnected' | 'reconnecting' | 'disabled';
export type DataLevel = 'second' | 'minute' | null;

export interface UseMarketDataWSReturn {
  prices: Map<string, PriceUpdate>;
  /**
   * Live five-level depth per subscribed symbol, from the `bids` / `asks` the
   * v1 `snapshot` / `tick` frames already carry. A symbol the source has no
   * depth for is absent; the depth panel falls back to the polled snapshot.
   * No frame field is added for this (issue #86 owns the tick shape).
   */
  orderBooks: Map<string, OrderBook>;
  connectionStatus: ConnectionStatus;
  dataLevel: DataLevel;
  ginlixDataEnabled: boolean;
  subscribe: (symbols: string[]) => void;
  unsubscribe: (symbols: string[]) => void;
}

/** The subset of a `snapshot` row this hook consumes. */
interface SnapshotRow {
  symbol?: string;
  price?: number | null;
  change?: number | null;
  change_pct?: number | null;
  previous_close?: number | null;
  open?: number | null;
  high?: number | null;
  low?: number | null;
  volume?: number | null;
  amount?: number | null;
  vwap?: number | null;
  as_of?: number | null;
  /** Five-level depth; null / absent when the source has none. */
  bids?: unknown;
  asks?: unknown;
}

/** A server frame, narrowed per `type`. */
interface WsFrame {
  type?: string;
  as_of?: number;
  symbols?: SnapshotRow[];
  symbol?: string;
  price?: number | null;
  change?: number | null;
  change_pct?: number | null;
  previous_close?: number | null;
  open?: number | null;
  high?: number | null;
  low?: number | null;
  volume?: number | null;
  amount?: number | null;
  vwap?: number | null;
  /** Depth repeated by every tick, like the day's figures above. */
  bids?: unknown;
  asks?: unknown;
  ts?: number;
  seq?: number;
  code?: string;
  message?: string;
}

// The backend spells a US class share as subscribed (BRK-B), but a feed that
// normalizes it may print BRK.B; a print belongs to each subscribed spelling.
function subscribedSpellings(subscribed: Map<string, number>, symbol: string): string[] {
  const share = usClassShare(symbol);
  if (!share) return [symbol];
  const spellings = [share.join('.'), share.join('-')].filter((s) => subscribed.has(s));
  return spellings.length > 0 ? spellings : [symbol];
}

function num(value: number | null | undefined): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

export default function useMarketDataWS(): UseMarketDataWSReturn {
  const queryClient = useQueryClient();
  // The realtime feed extends the `market` capability: no quotes at all means
  // nothing to stream.
  const marketEnabled = useFeatureEnabled('market');
  // `/ws/v1/market-data/*` is a separate capability: the deployment can serve
  // REST quotes while push is off (no Redis / ROOSTBOT_MARKET_WS unset), and
  // then the endpoint answers 503 `market_ws_unavailable`.
  const marketWsEnabled = useFeatureEnabled('market_ws');
  const wsEnabled = marketEnabled && marketWsEnabled;
  const [prices, setPrices] = useState<Map<string, PriceUpdate>>(() => new Map());
  const [orderBooks, setOrderBooks] = useState<Map<string, OrderBook>>(() => new Map());
  const [connectionStatus, setConnectionStatus] = useState<ConnectionStatus>('disconnected');
  const [dataLevel, setDataLevel] = useState<DataLevel>(null);
  const [ginlixDataEnabled, setGinlixDataEnabled] = useState(wsEnabled);

  const wsRef = useRef<WebSocket | null>(null);
  const subscribedRef = useRef<Map<string, number>>(new Map()); // symbol → refCount
  const backoffRef = useRef(INITIAL_BACKOFF_MS);
  const reconnectTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const staleTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const hiddenTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const intentionalCloseRef = useRef(false);
  const disabledRef = useRef(false);
  const mountedRef = useRef(true);

  // Day figures per symbol (from the snapshot frame, refreshed by every tick).
  const sessionDataRef = useRef<Map<string, SessionFigures>>(new Map());
  // Last applied tick seq per symbol: at-most-once still tolerates duplicates
  // and reordering, and a stale frame must not undo a newer price.
  const lastSeqRef = useRef<Map<string, number>>(new Map());
  // When each symbol's last print arrived, by this clock: the sweep below
  // ages prints out on it, so a skewed client clock cannot.
  const receivedAtRef = useRef<Map<string, number>>(new Map());

  const resetStaleTimer = useCallback((): void => {
    if (staleTimerRef.current) clearTimeout(staleTimerRef.current);
    staleTimerRef.current = setTimeout(() => {
      // No message received in STALE_TIMEOUT_MS — connection likely dead.
      if (wsRef.current && wsRef.current.readyState === WebSocket.OPEN) {
        wsRef.current.close(4000, 'Stale connection');
      }
    }, STALE_TIMEOUT_MS);
  }, []);

  /** Build the quote update for one symbol from a snapshot row or a tick. */
  const priceUpdateOf = useCallback(
    (
      symbol: string,
      price: number,
      change: number | null,
      changePercent: number | null,
      figures: SessionFigures,
      timestamp: number,
    ): PriceUpdate => {
      const venueTz = timezoneForSymbol(symbol);
      const barTime = utcMsToChartSec(timestamp, venueTz);
      const open = figures.open ?? price;
      const high = figures.high ?? price;
      const low = figures.low ?? price;
      return {
        symbol,
        price,
        open: figures.open,
        high: figures.high,
        low: figures.low,
        close: price,
        volume: figures.volume ?? 0,
        amount: figures.amount,
        vwap: figures.vwap,
        change,
        changePercent,
        timestamp,
        // v1 ticks carry the day's cumulative volume, not the print's own size:
        // the forming bar keeps a zero volume so the chart's fold cannot inflate
        // the day's total.
        barData: { time: barTime, open, high, low, close: price, volume: 0 },
      };
    },
    [],
  );

  const applySnapshot = useCallback(
    (frame: WsFrame): void => {
      const rows = Array.isArray(frame.symbols) ? frame.symbols : [];
      if (rows.length === 0) return;
      const now = Date.now();
      // Depth travels in the same rows as the quote; a null book in the frame
      // means the source has none, so a previously drawn book is dropped rather
      // than left to look live. Read it before the setState updater below: the
      // updater runs on the next render, after this callback has returned.
      const books = new Map<string, OrderBook | null>();
      for (const row of rows) {
        if (!row?.symbol || num(row.price) == null) continue;
        const book = parseOrderBook(row.bids, row.asks);
        for (const spelling of subscribedSpellings(subscribedRef.current, row.symbol)) {
          books.set(spelling, book);
        }
      }
      setPrices((prev) => {
        const next = new Map(prev);
        for (const row of rows) {
          if (!row?.symbol) continue;
          const price = num(row.price);
          if (price == null) continue; // placeholder row: no quote yet
          const figures: SessionFigures = {
            open: num(row.open),
            high: num(row.high),
            low: num(row.low),
            volume: num(row.volume),
            amount: num(row.amount),
            vwap: num(row.vwap),
          };
          sessionDataRef.current.set(row.symbol, figures);
          const previousClose = num(row.previous_close);
          const change = num(row.change) ?? (previousClose == null ? null : price - previousClose);
          const changePercent =
            num(row.change_pct) ?? (previousClose ? ((change ?? 0) / previousClose) * 100 : null);
          const timestamp = num(row.as_of) ?? frame.as_of ?? now;
          for (const spelling of subscribedSpellings(subscribedRef.current, row.symbol)) {
            receivedAtRef.current.set(spelling, now);
            next.set(spelling, priceUpdateOf(spelling, price, change, changePercent, figures, timestamp));
            writeQuoteFromWs(queryClient, spelling, { price, change, changePercent });
          }
        }
        return next;
      });
      if (books.size > 0) {
        setOrderBooks((prev) => {
          const next = new Map(prev);
          for (const [spelling, book] of books) {
            if (book) next.set(spelling, book);
            else next.delete(spelling);
          }
          return next;
        });
      }
    },
    [priceUpdateOf, queryClient],
  );

  const applyTick = useCallback(
    (frame: WsFrame): void => {
      if (!frame.symbol) return;
      const price = num(frame.price);
      if (price == null) return;
      // At-most-once delivery plus a server-side latest-wins merge means a tick
      // never needs to be replayed: a seq at or below the last one we applied is
      // a duplicate / an out-of-order frame, and applying it would move the
      // price backwards. Seq is per shard, so it is monotonic for one symbol.
      const seq = num(frame.seq);
      if (seq != null) {
        const last = lastSeqRef.current.get(frame.symbol);
        if (last != null && seq <= last) return;
        lastSeqRef.current.set(frame.symbol, seq);
      }
      const now = Date.now();
      const previousClose = num(frame.previous_close);
      const change = num(frame.change) ?? (previousClose == null ? null : price - previousClose);
      const changePercent =
        num(frame.change_pct) ?? (previousClose ? ((change ?? 0) / previousClose) * 100 : null);
      const timestamp = num(frame.ts) ?? now;
      // Ticks repeat the day's figures; merge them on top of the snapshot so the
      // header still fills when the first frame was a placeholder row.
      const base = sessionDataRef.current.get(frame.symbol) ?? NO_FIGURES;
      const figures: SessionFigures = {
        open: num(frame.open) ?? base.open,
        high: num(frame.high) ?? base.high,
        low: num(frame.low) ?? base.low,
        volume: num(frame.volume) ?? base.volume,
        amount: num(frame.amount) ?? base.amount,
        vwap: num(frame.vwap) ?? base.vwap,
      };
      sessionDataRef.current.set(frame.symbol, figures);
      const spellings = subscribedSpellings(subscribedRef.current, frame.symbol);
      const book = parseOrderBook(frame.bids, frame.asks);
      setPrices((prev) => {
        const next = new Map(prev);
        for (const spelling of spellings) {
          receivedAtRef.current.set(spelling, now);
          next.set(spelling, priceUpdateOf(spelling, price, change, changePercent, figures, timestamp));
        }
        return next;
      });
      setOrderBooks((prev) => {
        const next = new Map(prev);
        for (const spelling of spellings) {
          if (book) next.set(spelling, book);
          else next.delete(spelling);
        }
        return next;
      });
      for (const spelling of spellings) {
        writeQuoteFromWs(queryClient, spelling, { price, change, changePercent });
      }
    },
    [priceUpdateOf, queryClient],
  );

  const processMessage = useCallback(
    (event: MessageEvent): void => {
      resetStaleTimer();

      let msg: WsFrame;
      try {
        msg = JSON.parse(event.data as string) as WsFrame;
      } catch {
        return; // keepalive or unparseable
      }

      if (msg.type === 'ping') {
        // Server heartbeat: answer so it does not time us out as idle.
        if (wsRef.current && wsRef.current.readyState === WebSocket.OPEN) {
          wsRef.current.send(JSON.stringify({ type: 'pong' }));
        }
        return;
      }
      if (msg.type === 'error') {
        // Fatal: the server is about to close. Stop reconnecting and let the
        // polled quotes take over — the UI shows `disabled` instead of
        // spinning on a socket that cannot serve this deployment.
        console.warn('[WS] server error frame:', msg.code, msg.message);
        disabledRef.current = true;
        setConnectionStatus('disabled');
        setGinlixDataEnabled(false);
        return;
      }
      if (msg.type === 'snapshot') {
        applySnapshot(msg);
        return;
      }
      if (msg.type === 'tick') {
        applyTick(msg);
        return;
      }
      // Unrecognised (status, keepalive, etc.) — drop.
    },
    [applySnapshot, applyTick, resetStaleTimer],
  );

  const connect = useCallback(async (): Promise<void> => {
    if (!wsEnabled || disabledRef.current || !mountedRef.current) return;
    if (wsRef.current && wsRef.current.readyState <= WebSocket.OPEN) return;

    setGinlixDataEnabled(true);
    setConnectionStatus('connecting');
    intentionalCloseRef.current = false;

    // From the shared cache, so a tab resuming past expiry does not present the
    // same dead token on every reconnect.
    const token = await getAccessToken();
    if (!mountedRef.current) return;
    // The interest set travels in the query string: a reconnect re-subscribes
    // exactly what this tab watches, and the first frame is a full snapshot.
    const base = getMarketDataWSUrl('stock', [...subscribedRef.current.keys()]);
    const sep = base.includes('?') ? '&' : '?';
    const url = token ? `${base}${sep}token=${encodeURIComponent(token)}` : base;

    let ws: WebSocket;
    try {
      ws = new WebSocket(url);
    } catch {
      scheduleReconnect();
      return;
    }
    wsRef.current = ws;

    ws.onopen = () => {
      if (!mountedRef.current) {
        ws.close();
        return;
      }
      setConnectionStatus('connected');
      setDataLevel('second');
      backoffRef.current = INITIAL_BACKOFF_MS;
      resetStaleTimer();
      // Symbols added while the socket was still connecting are not in the URL.
      if (subscribedRef.current.size > 0) {
        ws.send(JSON.stringify({ action: 'subscribe', symbols: [...subscribedRef.current.keys()] }));
      }
    };

    ws.onmessage = processMessage;

    ws.onclose = (event) => {
      if (staleTimerRef.current) clearTimeout(staleTimerRef.current);
      wsRef.current = null;
      setDataLevel(null);
      // A new connection may see a restarted seq counter (Redis restart): the
      // first snapshot is the authority, so seq dedupe state does not survive it.
      lastSeqRef.current.clear();
      // A tick from a closed socket is history: the next connection is live
      // only once it delivers one of its own. Depth goes with it.
      setPrices((prev) => (prev.size ? new Map() : prev));
      setOrderBooks((prev) => (prev.size ? new Map() : prev));

      if (!mountedRef.current) return;

      // Already disabled (error frame) — don't override.
      if (disabledRef.current) {
        setConnectionStatus('disabled');
        return;
      }

      if (intentionalCloseRef.current) {
        setConnectionStatus('disconnected');
        return;
      }

      console.info('[WS] closed: code=%d reason=%s — falling back to polled quotes', event.code, event.reason);
      setConnectionStatus('reconnecting');
      scheduleReconnect();
    };

    ws.onerror = () => {
      // onerror is always followed by onclose — onclose handles reconnect/disable.
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [processMessage, resetStaleTimer, wsEnabled]);

  const scheduleReconnect = useCallback((): void => {
    if (disabledRef.current || !mountedRef.current) return;
    if (reconnectTimerRef.current) clearTimeout(reconnectTimerRef.current);
    const jitter = Math.random() * 500;
    const delay = Math.min(backoffRef.current + jitter, MAX_BACKOFF_MS);
    backoffRef.current = Math.min(backoffRef.current * BACKOFF_MULTIPLIER, MAX_BACKOFF_MS);
    reconnectTimerRef.current = setTimeout(() => {
      reconnectTimerRef.current = null;
      connect();
    }, delay);
  }, [connect]);

  const disconnect = useCallback((): void => {
    intentionalCloseRef.current = true;
    setDataLevel(null);
    if (reconnectTimerRef.current) {
      clearTimeout(reconnectTimerRef.current);
      reconnectTimerRef.current = null;
    }
    if (staleTimerRef.current) {
      clearTimeout(staleTimerRef.current);
      staleTimerRef.current = null;
    }
    if (wsRef.current) {
      wsRef.current.close(1000, 'Client disconnect');
      wsRef.current = null;
    }
  }, []);

  const subscribe = useCallback((symbols: string[]): void => {
    if (!Array.isArray(symbols) || symbols.length === 0) return;
    const upper = symbols.map((s) => s.toUpperCase());
    const newSymbols: string[] = [];
    upper.forEach((s) => {
      const prev = subscribedRef.current.get(s) || 0;
      subscribedRef.current.set(s, prev + 1);
      if (prev === 0) newSymbols.push(s);
    });

    if (newSymbols.length > 0 && wsRef.current && wsRef.current.readyState === WebSocket.OPEN) {
      wsRef.current.send(JSON.stringify({ action: 'subscribe', symbols: newSymbols }));
    }
    // Not open (connecting / reconnecting) is fine: `onopen` sends the whole set.
    // Off / disabled is fine too: the polled quotes keep the surface filled.
  }, []);

  const unsubscribe = useCallback((symbols: string[]): void => {
    if (!Array.isArray(symbols) || symbols.length === 0) return;
    const upper = symbols.map((s) => s.toUpperCase());
    const removedSymbols: string[] = [];
    upper.forEach((s) => {
      const count = subscribedRef.current.get(s) || 0;
      if (count <= 1) {
        subscribedRef.current.delete(s);
        removedSymbols.push(s);
      } else {
        subscribedRef.current.set(s, count - 1);
      }
    });

    if (removedSymbols.length > 0) {
      for (const symbol of removedSymbols) {
        sessionDataRef.current.delete(symbol);
        lastSeqRef.current.delete(symbol);
      }
      setOrderBooks((prev) => {
        if (!removedSymbols.some((symbol) => prev.has(symbol))) return prev;
        const next = new Map(prev);
        for (const symbol of removedSymbols) next.delete(symbol);
        return next;
      });
      if (wsRef.current && wsRef.current.readyState === WebSocket.OPEN) {
        wsRef.current.send(JSON.stringify({ action: 'unsubscribe', symbols: removedSymbols }));
      }
    }
  }, []);

  // Auto-connect on mount — and only while both flags are on. Turning either
  // off tears the socket down; turning them back on connects again.
  useEffect(() => {
    mountedRef.current = true;
    if (!wsEnabled) {
      disabledRef.current = true;
      return () => {
        mountedRef.current = false;
      };
    }
    disabledRef.current = false;
    connect();
    return () => {
      mountedRef.current = false;
      disconnect();
    };
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [wsEnabled]);

  // Drop prints past TICK_MAX_AGE_MS, so a symbol that stopped trading (the
  // close, a halt, a thin name) falls back to its polled quote instead of
  // reading Live with its last print.
  useEffect(() => {
    const sweep = setInterval(() => {
      const cutoff = Date.now() - TICK_MAX_AGE_MS;
      setPrices((prev) => {
        const fresh = [...prev].filter(([sym]) => (receivedAtRef.current.get(sym) ?? 0) >= cutoff);
        return fresh.length === prev.size ? prev : new Map(fresh);
      });
      setOrderBooks((prev) => {
        const fresh = [...prev].filter(([sym]) => (receivedAtRef.current.get(sym) ?? 0) >= cutoff);
        return fresh.length === prev.size ? prev : new Map(fresh);
      });
    }, TICK_SWEEP_MS);
    return () => clearInterval(sweep);
  }, []);

  // Page visibility: close after 60s hidden, reconnect on visible.
  useEffect(() => {
    const handleVisibility = (): void => {
      if (document.hidden) {
        hiddenTimerRef.current = setTimeout(() => {
          disconnect();
        }, HIDDEN_CLOSE_DELAY_MS);
      } else {
        if (hiddenTimerRef.current) {
          clearTimeout(hiddenTimerRef.current);
          hiddenTimerRef.current = null;
        }
        // Reconnect if not connected and not disabled.
        if (!disabledRef.current && (!wsRef.current || wsRef.current.readyState > WebSocket.OPEN)) {
          connect();
        }
      }
    };

    document.addEventListener('visibilitychange', handleVisibility);
    return () => {
      document.removeEventListener('visibilitychange', handleVisibility);
      if (hiddenTimerRef.current) clearTimeout(hiddenTimerRef.current);
    };
  }, [connect, disconnect]);

  // With either feature off the surface reads as disabled even before/without
  // the (stateful) connect path: fail closed on the flags themselves.
  return {
    prices: wsEnabled ? prices : EMPTY_PRICES,
    orderBooks: wsEnabled ? orderBooks : EMPTY_ORDER_BOOKS,
    connectionStatus: wsEnabled ? connectionStatus : 'disabled',
    dataLevel,
    ginlixDataEnabled: wsEnabled && ginlixDataEnabled,
    subscribe,
    unsubscribe,
  };
}
