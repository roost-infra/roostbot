// @vitest-environment jsdom
/**
 * The A-share widgets' four states, asserted on the pure views (ADR 0019 §6):
 * a widget must render its content, say "empty" without drawing blanks, say
 * "error" with a way to retry, and keep its content up with the print time when
 * the data is stale — never a blank card.
 */
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { cleanup, render, screen, fireEvent } from '@testing-library/react';
import { MemoryRouter } from 'react-router';
import type { ReactElement } from 'react';

import '@/test/domEnv';
import i18n, { initI18n } from '@/i18n';
import enUS from '@/locales/en-US.json';
import zhCN from '@/locales/zh-CN.json';

import { AshareIndicesView } from '../AshareIndicesWidget';
import type { AshareIndicesViewProps } from '../AshareIndicesWidget';
import { AshareWatchlistBoardView } from '../AshareWatchlistBoardWidget';
import type { AshareWatchlistBoardViewProps } from '../AshareWatchlistBoardWidget';
import { AshareAgentDeskView } from '../AshareAgentDeskWidget';
import type { AshareAgentDeskViewProps } from '../AshareAgentDeskWidget';
import { AshareHealthView } from '../AshareHealthWidget';
import type { AshareHealthViewProps } from '../AshareHealthWidget';
import type { AshareHealth } from '../../../utils/ashare';
import type { WatchlistRow } from '../../../hooks/useWatchlistData';

beforeAll(async () => {
  // The repo's vitest setup is not wired into a config yet; hand this file both
  // catalogs so `t()` returns real strings (same pattern as the Knowledge tests).
  await initI18n({ 'en-US': { translation: enUS }, 'zh-CN': { translation: zhCN } });
  await i18n.changeLanguage('en-US');
});

afterEach(cleanup);

function renderView(ui: ReactElement) {
  return render(<MemoryRouter>{ui}</MemoryRouter>);
}

const idle = {
  loading: false,
  error: null,
  stale: false,
  refetch: vi.fn(),
};

// --- ashare.indices -------------------------------------------------------

function indicesProps(over: Partial<AshareIndicesViewProps> = {}): AshareIndicesViewProps {
  return {
    ...idle,
    asOf: null,
    tiles: [
      { symbol: '000001.SH', name: 'SSE Composite', price: 3500.12, change: 12.3, changePercent: 0.35 },
      { symbol: '399001.SZ', name: 'SZSE Component', price: 11000.5, change: -40.2, changePercent: -0.36 },
    ],
    ...over,
  };
}

describe('ashare.indices', () => {
  it('draws the index strip with its levels and moves', () => {
    renderView(<AshareIndicesView {...indicesProps()} />);
    expect(screen.getByTestId('ashare-indices')).toBeInTheDocument();
    expect(screen.getByText('SSE Composite')).toBeInTheDocument();
    expect(screen.getByText('3500.12')).toBeInTheDocument();
    expect(screen.getByText('+0.35%')).toBeInTheDocument();
    expect(screen.getByText('-0.36%')).toBeInTheDocument();
  });

  it('says "no quotes" when no tile carries a level', () => {
    renderView(
      <AshareIndicesView
        {...indicesProps({
          tiles: [{ symbol: '000001.SH', name: 'SSE Composite', price: null, change: null, changePercent: null }],
        })}
      />,
    );
    expect(screen.getByText('No index quotes')).toBeInTheDocument();
    expect(screen.queryByTestId('ashare-indices')).toBeNull();
  });

  it('draws the error state and retries', () => {
    const refetch = vi.fn();
    renderView(<AshareIndicesView {...indicesProps({ tiles: [], error: new Error('boom'), refetch })} />);
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('keeps the tiles up and prints the print time when stale', () => {
    renderView(
      <AshareIndicesView
        {...indicesProps({ stale: true, asOf: Date.UTC(2026, 10, 29, 1, 31, 2) })}
      />,
    );
    expect(screen.getByTestId('ashare-indices')).toBeInTheDocument();
    expect(screen.getByText('3500.12')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
    expect(screen.getByTestId('ashare-as-of')).toHaveTextContent(/as of/i);
  });
});

// --- ashare.watchlistBoard ------------------------------------------------

function row(over: Partial<WatchlistRow> = {}): WatchlistRow {
  return {
    watchlist_item_id: 'w1',
    symbol: '600519.SH',
    price: 1680,
    change: 12,
    changePercent: 0.72,
    isPositive: true,
    quoteAvailable: true,
    currency: 'CNY',
    assetClass: 'stock',
    places: 2,
    ...over,
  };
}

function boardProps(over: Partial<AshareWatchlistBoardViewProps> = {}): AshareWatchlistBoardViewProps {
  return {
    ...idle,
    asOf: null,
    rows: [row()],
    marketStatus: null,
    onAdd: vi.fn(),
    ...over,
  };
}

describe('ashare.watchlistBoard', () => {
  it('draws the reader’s symbols', () => {
    renderView(<AshareWatchlistBoardView {...boardProps()} />);
    expect(screen.getByTestId('ashare-watchlist-board')).toBeInTheDocument();
    expect(screen.getByText('600519.SH')).toBeInTheDocument();
  });

  it('offers the add action when the list is empty', () => {
    const onAdd = vi.fn();
    renderView(<AshareWatchlistBoardView {...boardProps({ rows: [], onAdd })} />);
    expect(screen.getByText('Watchlist is empty')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /add a symbol/i }));
    expect(onAdd).toHaveBeenCalledOnce();
  });

  it('draws the error state', () => {
    renderView(<AshareWatchlistBoardView {...boardProps({ rows: [], error: new Error('boom') })} />);
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
  });

  it('keeps the rows and prints the print time when stale', () => {
    renderView(
      <AshareWatchlistBoardView
        {...boardProps({ stale: true, asOf: Date.UTC(2026, 10, 29, 1, 31, 2) })}
      />,
    );
    expect(screen.getByText('600519.SH')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
  });
});

// --- ashare.agentDesk -----------------------------------------------------

function deskProps(over: Partial<AshareAgentDeskViewProps> = {}): AshareAgentDeskViewProps {
  return {
    ...idle,
    asOf: null,
    threads: [{ id: 't1', title: 'Morning scan', updatedAt: '2026-11-29T01:00:00Z' }],
    census: { total: 3, attention: 1, running: 1, scheduled: 1 },
    ...over,
  };
}

describe('ashare.agentDesk', () => {
  it('lists the open threads and the automations census', () => {
    renderView(<AshareAgentDeskView {...deskProps()} />);
    expect(screen.getByTestId('ashare-agent-desk')).toBeInTheDocument();
    expect(screen.getByText('Morning scan')).toBeInTheDocument();
    expect(screen.getByText('need attention')).toBeInTheDocument();
    expect(screen.getByText('running')).toBeInTheDocument();
  });

  it('says the desk is empty when both lists are', () => {
    renderView(
      <AshareAgentDeskView
        {...deskProps({ threads: [], census: { total: 0, attention: 0, running: 0, scheduled: 0 } })}
      />,
    );
    expect(screen.getByText('Nothing on the desk')).toBeInTheDocument();
  });

  it('draws the error state', () => {
    renderView(
      <AshareAgentDeskView
        {...deskProps({
          threads: [],
          census: { total: 0, attention: 0, running: 0, scheduled: 0 },
          error: new Error('boom'),
        })}
      />,
    );
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
  });

  it('keeps the threads up and prints the read time when stale', () => {
    renderView(
      <AshareAgentDeskView
        {...deskProps({ stale: true, asOf: Date.UTC(2026, 10, 29, 1, 31, 2) })}
      />,
    );
    expect(screen.getByText('Morning scan')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
  });
});

// --- ashare.health --------------------------------------------------------

function health(over: Partial<AshareHealth> = {}): AshareHealth {
  return {
    configured: true,
    upstream: 'ok',
    consecutiveFailures: 0,
    lastStatus: 200,
    lastError: null,
    lastSuccessAt: '2026-11-29T01:30:00Z',
    lastFailureAt: null,
    cooldownUntil: null,
    retryAfterSecs: null,
    asOf: '2026-11-29T01:31:02Z',
    sources: [],
    ...over,
  };
}

function healthProps(over: Partial<AshareHealthViewProps> = {}): AshareHealthViewProps {
  return {
    ...idle,
    health: health(),
    wsStatus: 'connected',
    asOf: '2026-11-29T01:31:02Z',
    ...over,
  };
}

describe('ashare.health', () => {
  it('draws the upstream state and the push connection', () => {
    renderView(<AshareHealthView {...healthProps()} />);
    expect(screen.getByTestId('ashare-health')).toBeInTheDocument();
    expect(screen.getByText('OK')).toBeInTheDocument();
    expect(screen.getByText('Live')).toBeInTheDocument();
  });

  it('says "no market upstream" when the server has none configured', () => {
    renderView(<AshareHealthView {...healthProps({ health: health({ configured: false }) })} />);
    expect(screen.getByText('No market upstream')).toBeInTheDocument();
  });

  it('draws the error state', () => {
    renderView(
      <AshareHealthView {...healthProps({ health: null, error: new Error('boom'), asOf: null })} />,
    );
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
  });

  it('marks a degraded upstream stale and keeps the reading on screen', () => {
    renderView(<AshareHealthView {...healthProps({ health: health({ upstream: 'degraded' }), stale: true })} />);
    expect(screen.getByText('Degraded')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
  });

  it('lists each source’s breaker state', () => {
    renderView(
      <AshareHealthView
        {...healthProps({
          health: health({
            sources: [
              { source: 'eastmoney', state: 'ok', consecutiveFailures: 0, lastStatus: 200, lastError: null, lastSuccessAt: null },
              { source: 'tencent', state: 'degraded', consecutiveFailures: 2, lastStatus: 500, lastError: 'bad gateway', lastSuccessAt: null },
            ],
          }),
        })}
      />,
    );
    expect(screen.getByText('eastmoney')).toBeInTheDocument();
    expect(screen.getByText('tencent')).toBeInTheDocument();
    expect(screen.getByText('×2')).toBeInTheDocument();
  });
});
