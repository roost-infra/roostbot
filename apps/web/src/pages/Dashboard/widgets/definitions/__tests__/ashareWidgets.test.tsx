// @vitest-environment jsdom
/**
 * The A-share widgets' four states, asserted on the pure views (ADR 0019 §6):
 * a widget must render its content, say "empty" without drawing blanks, say
 * "error" with a way to retry, and keep its content up with the print time when
 * the data is stale — never a blank card.
 */
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { cleanup, render, screen, fireEvent, within } from '@testing-library/react';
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
import type {
  AshareBreadth,
  AshareComboRisk,
  AshareHealth,
  AshareIndicators,
  AshareLimitPoolItem,
  AshareLimitPools,
  AshareRank,
  AshareSectors,
  AshareSentiment,
  AshareSentimentTrendPoint,
  AshareUnusual,
  AshareUnusualItem,
  AshareVolumeSurge,
} from '../../../utils/ashare';
import { AshareBreadthView } from '../AshareBreadthWidget';
import type { AshareBreadthViewProps } from '../AshareBreadthWidget';
import { AshareMoversBoardView } from '../AshareMoversBoardWidget';
import type { AshareMoversBoardViewProps } from '../AshareMoversBoardWidget';
import { AshareSectorHeatView } from '../AshareSectorHeatWidget';
import type { AshareSectorHeatViewProps } from '../AshareSectorHeatWidget';
import { AshareVolumeSurgeView } from '../AshareVolumeSurgeWidget';
import type { AshareVolumeSurgeViewProps } from '../AshareVolumeSurgeWidget';
import { AshareTechnicalsView } from '../AshareTechnicalsWidget';
import type { AshareTechnicalsViewProps } from '../AshareTechnicalsWidget';
import { AshareLimitPoolsView } from '../AshareLimitPoolsWidget';
import type { AshareLimitPoolsViewProps } from '../AshareLimitPoolsWidget';
import { AshareSentimentView } from '../AshareSentimentWidget';
import type { AshareSentimentViewProps } from '../AshareSentimentWidget';
import { AshareUnusualView } from '../AshareUnusualWidget';
import type { AshareUnusualViewProps } from '../AshareUnusualWidget';
import { AshareComboRiskView } from '../AshareComboRiskWidget';
import type { AshareComboRiskViewProps } from '../AshareComboRiskWidget';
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

// --- ashare.breadth -------------------------------------------------------

const BUCKETS = ['≤-9', '-9~-7', '-7~-5', '-5~-3', '-3~-1', '-1~0', '0', '0~1', '1~3', '3~5', '5~7', '7~9', '≥9'];
const COUNTS = [1, 0, 2, 1, 1, 0, 1, 3, 2, 0, 1, 0, 1];

function breadth(over: Partial<AshareBreadth> = {}): AshareBreadth {
  return {
    asOf: Date.UTC(2026, 10, 29, 1, 31, 2),
    stale: false,
    total: 13,
    up: 7,
    down: 5,
    flat: 1,
    limitUp: 2,
    limitDown: 1,
    temperature: 0.538,
    distribution: BUCKETS.map((bucket, i) => ({ bucket, count: COUNTS[i] })),
    ...over,
  };
}

function breadthProps(over: Partial<AshareBreadthViewProps> = {}): AshareBreadthViewProps {
  return { ...idle, breadth: breadth(), asOf: Date.UTC(2026, 10, 29, 1, 31, 2), ...over };
}

describe('ashare.breadth', () => {
  it('draws the temperature, tallies and distribution', () => {
    renderView(<AshareBreadthView {...breadthProps()} />);
    expect(screen.getByTestId('ashare-breadth')).toBeInTheDocument();
    expect(screen.getByText('53.8%')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-breadth-distribution').children).toHaveLength(13);
  });

  it('says "no breadth data" when the market answered nothing', () => {
    renderView(
      <AshareBreadthView {...breadthProps({ breadth: breadth({ total: 0, distribution: [] }) })} />,
    );
    expect(screen.getByText('No breadth data')).toBeInTheDocument();
    expect(screen.queryByTestId('ashare-breadth')).toBeNull();
  });

  it('draws the error state and retries', () => {
    const refetch = vi.fn();
    renderView(<AshareBreadthView {...breadthProps({ breadth: null, error: new Error('boom'), refetch })} />);
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('keeps the figures up and marks the time stale', () => {
    renderView(<AshareBreadthView {...breadthProps({ stale: true })} />);
    expect(screen.getByTestId('ashare-breadth')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
  });
});

// --- ashare.moversBoard ---------------------------------------------------

function movers(over: Partial<AshareRank> = {}): AshareRank {
  return {
    asOf: Date.UTC(2026, 10, 29, 1, 31, 2),
    stale: false,
    field: 'change',
    order: 'desc',
    items: [
      { symbol: '600519.SH', name: '贵州茅台', price: 1680, changePct: 2.31, volumeRatio: 1.2, turnover: 0.83, amplitude: 3.1, amount: 1.2e9 },
      { symbol: '300750.SZ', name: '宁德时代', price: 210, changePct: -1.2, volumeRatio: 0.9, turnover: 1.1, amplitude: 4.2, amount: 8.0e8 },
    ],
    ...over,
  };
}

function moversProps(over: Partial<AshareMoversBoardViewProps> = {}): AshareMoversBoardViewProps {
  return {
    ...idle,
    rank: movers(),
    field: 'change',
    onFieldChange: vi.fn(),
    asOf: Date.UTC(2026, 10, 29, 1, 31, 2),
    ...over,
  };
}

describe('ashare.moversBoard', () => {
  it('draws the rows under the active field', () => {
    renderView(<AshareMoversBoardView {...moversProps()} />);
    expect(screen.getByTestId('ashare-movers-board')).toBeInTheDocument();
    expect(screen.getByText('贵州茅台')).toBeInTheDocument();
    expect(screen.getAllByText('+2.31%').length).toBeGreaterThan(0);
    expect(screen.getAllByText('-1.20%').length).toBeGreaterThan(0);
    expect(screen.getByText(/2 stocks/)).toBeInTheDocument();
  });

  it('switches the sort field from the tabs', () => {
    const onFieldChange = vi.fn();
    renderView(<AshareMoversBoardView {...moversProps({ onFieldChange })} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Vol ratio' }));
    expect(onFieldChange).toHaveBeenCalledWith('volume_ratio');
  });

  it('says "no movers" instead of drawing an empty table', () => {
    renderView(<AshareMoversBoardView {...moversProps({ rank: movers({ items: [] }) })} />);
    expect(screen.getByText('No movers')).toBeInTheDocument();
  });

  it('draws the error state and retries', () => {
    const refetch = vi.fn();
    renderView(<AshareMoversBoardView {...moversProps({ rank: null, error: new Error('boom'), refetch })} />);
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('keeps the table up and marks the time stale', () => {
    renderView(<AshareMoversBoardView {...moversProps({ stale: true })} />);
    expect(screen.getByText('贵州茅台')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
  });
});

// --- ashare.sectorHeat ----------------------------------------------------

function sectors(over: Partial<AshareSectors> = {}): AshareSectors {
  return {
    asOf: Date.UTC(2026, 10, 29, 1, 31, 2),
    stale: false,
    kind: 'industry',
    items: [
      { name: '半导体设备', code: 'BK1326', changePct: 17.6, up: 25, down: 0, leading: '三佳科技', amount: 4.4e10 },
      { name: '白酒', code: 'BK0477', changePct: -1.24, up: 3, down: 12, leading: '贵州茅台', amount: 9.8e9 },
    ],
    ...over,
  };
}

function sectorProps(over: Partial<AshareSectorHeatViewProps> = {}): AshareSectorHeatViewProps {
  return {
    ...idle,
    sectors: sectors(),
    kind: 'industry',
    onKindChange: vi.fn(),
    asOf: Date.UTC(2026, 10, 29, 1, 31, 2),
    ...over,
  };
}

describe('ashare.sectorHeat', () => {
  it('draws each sector with its move and breadth', () => {
    renderView(<AshareSectorHeatView {...sectorProps()} />);
    expect(screen.getByTestId('ashare-sector-heat')).toBeInTheDocument();
    expect(screen.getByText('半导体设备')).toBeInTheDocument();
    expect(screen.getByText('+17.60%')).toBeInTheDocument();
    expect(screen.getByText(/-1\.24%/)).toBeInTheDocument();
  });

  it('switches between industry and concept', () => {
    const onKindChange = vi.fn();
    renderView(<AshareSectorHeatView {...sectorProps({ onKindChange })} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Concept' }));
    expect(onKindChange).toHaveBeenCalledWith('concept');
  });

  it('says "no sector data" when the list is empty', () => {
    renderView(<AshareSectorHeatView {...sectorProps({ sectors: sectors({ items: [] }) })} />);
    expect(screen.getByText('No sector data')).toBeInTheDocument();
  });

  it('draws the error state and retries', () => {
    const refetch = vi.fn();
    renderView(<AshareSectorHeatView {...sectorProps({ sectors: null, error: new Error('boom'), refetch })} />);
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('keeps the tiles up and marks the time stale', () => {
    renderView(<AshareSectorHeatView {...sectorProps({ stale: true })} />);
    expect(screen.getByText('半导体设备')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
  });
});

// --- ashare.volumeSurge ---------------------------------------------------

function surge(over: Partial<AshareVolumeSurge> = {}): AshareVolumeSurge {
  return {
    asOf: Date.UTC(2026, 10, 29, 1, 31, 2),
    stale: false,
    days: 5,
    items: [
      { symbol: '300750.SZ', name: '宁德时代', ratio: 3.0, amount: 8.0e9, days: 5, changePct: 3.4 },
      { symbol: '600519.SH', name: '贵州茅台', ratio: 1.2, amount: 1.2e9, days: 5, changePct: 0.8 },
    ],
    ...over,
  };
}

function surgeProps(over: Partial<AshareVolumeSurgeViewProps> = {}): AshareVolumeSurgeViewProps {
  return {
    ...idle,
    surge: surge(),
    days: 5,
    onDaysChange: vi.fn(),
    asOf: Date.UTC(2026, 10, 29, 1, 31, 2),
    ...over,
  };
}

describe('ashare.volumeSurge', () => {
  it('draws the ratio board', () => {
    renderView(<AshareVolumeSurgeView {...surgeProps()} />);
    expect(screen.getByTestId('ashare-volume-surge')).toBeInTheDocument();
    expect(screen.getByText('宁德时代')).toBeInTheDocument();
    expect(screen.getByText('3.00×')).toBeInTheDocument();
  });

  it('chooses another look-back window', () => {
    const onDaysChange = vi.fn();
    renderView(<AshareVolumeSurgeView {...surgeProps({ onDaysChange })} />);
    fireEvent.click(screen.getByRole('button', { name: '10d' }));
    expect(onDaysChange).toHaveBeenCalledWith(10);
  });

  it('says "no surge candidates" when the board is empty', () => {
    renderView(<AshareVolumeSurgeView {...surgeProps({ surge: surge({ items: [] }) })} />);
    expect(screen.getByText('No surge candidates')).toBeInTheDocument();
  });

  it('draws the error state and retries', () => {
    const refetch = vi.fn();
    renderView(<AshareVolumeSurgeView {...surgeProps({ surge: null, error: new Error('boom'), refetch })} />);
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('keeps the board up and marks the time stale', () => {
    renderView(<AshareVolumeSurgeView {...surgeProps({ stale: true })} />);
    expect(screen.getByText('宁德时代')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
  });
});

// --- ashare.technicals ----------------------------------------------------

function technicals(over: Partial<AshareIndicators> = {}): AshareIndicators {
  const bars = Array.from({ length: 6 }, (_, i) => ({
    time: `2026-11-2${i}`,
    open: 10,
    high: 11,
    low: 9.5,
    close: 10 + i * 0.1,
    volume: 1000,
  }));
  return {
    asOf: Date.UTC(2026, 10, 29, 1, 31, 2),
    stale: false,
    symbol: '600519.SH',
    period: '1day',
    bars,
    lines: {
      ma: {
        ma5: [null, null, null, null, 10.2, 10.3],
        ma20: [null, null, null, null, null, 10.1],
        ma60: [],
      },
      macd: {
        dif: [null, 0.1, 0.2, 0.15, 0.3, 0.35],
        dea: [null, 0.05, 0.1, 0.12, 0.2, 0.28],
        hist: [null, 0.1, 0.2, 0.06, 0.2, 0.14],
      },
      rsi: {
        rsi6: [null, 55, 60, 58, 62, 65],
        rsi12: [null, 52, 55, 54, 57, 59],
        rsi24: [null, 50, 51, 52, 53, 54],
      },
    },
    ...over,
  };
}

function technicalsProps(over: Partial<AshareTechnicalsViewProps> = {}): AshareTechnicalsViewProps {
  return {
    ...idle,
    symbol: '600519.SH',
    onSymbolChange: vi.fn(),
    indicators: technicals(),
    asOf: Date.UTC(2026, 10, 29, 1, 31, 2),
    ...over,
  };
}

describe('ashare.technicals', () => {
  it('draws the MA / MACD / RSI charts for the configured symbol', () => {
    renderView(<AshareTechnicalsView {...technicalsProps()} />);
    expect(screen.getByTestId('ashare-technicals')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-technicals-ma')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-technicals-macd')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-technicals-rsi')).toBeInTheDocument();
    expect(screen.getByRole('combobox')).toHaveValue('600519.SH');
  });

  it('reports the chosen symbol', () => {
    const onSymbolChange = vi.fn();
    renderView(<AshareTechnicalsView {...technicalsProps({ onSymbolChange })} />);
    fireEvent.change(screen.getByRole('combobox'), { target: { value: '300750.SZ' } });
    expect(onSymbolChange).toHaveBeenCalledWith('300750.SZ');
  });

  it('says "no indicator data" when no bars came back', () => {
    renderView(<AshareTechnicalsView {...technicalsProps({ indicators: technicals({ bars: [] }) })} />);
    expect(screen.getByText('No indicator data')).toBeInTheDocument();
  });

  it('draws the error state and retries', () => {
    const refetch = vi.fn();
    renderView(<AshareTechnicalsView {...technicalsProps({ indicators: null, error: new Error('boom'), refetch })} />);
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('keeps the charts up and marks the time stale', () => {
    renderView(<AshareTechnicalsView {...technicalsProps({ stale: true })} />);
    expect(screen.getByTestId('ashare-technicals-ma')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
  });
});

// --- ashare.limitPools ----------------------------------------------------

function poolItem(over: Partial<AshareLimitPoolItem> = {}): AshareLimitPoolItem {
  return {
    symbol: '000158.SZ',
    name: '常山北明',
    price: 15.27,
    changePct: 10.0144,
    amount: 3.67498032e8,
    turnoverRate: 1.513,
    floatMarketCap: 2.428912845915e10,
    totalMarketCap: 2.4410877314e10,
    boards: 2,
    firstSealTime: '09:25:00',
    lastSealTime: '09:25:00',
    sealAmount: 4.24882115e8,
    brokenTimes: 0,
    limitPrice: null,
    amplitude: null,
    peRatio: null,
    industry: 'IT服务Ⅱ',
    limitStat: { days: 2, times: 2 },
    ...over,
  };
}

function limitPools(over: Partial<AshareLimitPools> = {}): AshareLimitPools {
  return {
    asOf: Date.UTC(2026, 10, 26, 7, 0, 0),
    stale: false,
    kind: 'up',
    date: '2026-11-27',
    requestedDate: '2026-11-29',
    count: 1,
    items: [poolItem()],
    ...over,
  };
}

function limitPoolsProps(over: Partial<AshareLimitPoolsViewProps> = {}): AshareLimitPoolsViewProps {
  return {
    ...idle,
    limitPools: limitPools(),
    kind: 'up',
    onKindChange: vi.fn(),
    asOf: Date.UTC(2026, 10, 26, 7, 0, 0),
    ...over,
  };
}

describe('ashare.limitPools', () => {
  it('draws the pool with the actual data day the endpoint answered', () => {
    renderView(<AshareLimitPoolsView {...limitPoolsProps()} />);
    expect(screen.getByTestId('ashare-limit-pools')).toBeInTheDocument();
    expect(screen.getByText('常山北明')).toBeInTheDocument();
    expect(screen.getByText('15.27')).toBeInTheDocument();
    expect(screen.getByText('+10.01%')).toBeInTheDocument();
    expect(screen.getByText('424.9M')).toBeInTheDocument();
    expect(screen.getByText('09:25:00')).toBeInTheDocument();
    // The requested day was a Sunday; the header states the day it actually got.
    expect(screen.getByTestId('ashare-limit-pools-date')).toHaveTextContent('Nov 27, 2026');
  });

  it('switches the pool from the kind tabs', () => {
    const onKindChange = vi.fn();
    renderView(<AshareLimitPoolsView {...limitPoolsProps({ onKindChange })} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Limit down' }));
    expect(onKindChange).toHaveBeenCalledWith('down');
  });

  it('draws the down pool with consecutive limit-downs and opens', () => {
    renderView(
      <AshareLimitPoolsView
        {...limitPoolsProps({
          kind: 'down',
          limitPools: limitPools({ kind: 'down', items: [poolItem({ boards: 3, brokenTimes: 2 })] }),
        })}
      />,
    );
    expect(screen.getByText('Down boards')).toBeInTheDocument();
    expect(screen.getByText('Opens')).toBeInTheDocument();
    expect(screen.getByText('3')).toBeInTheDocument();
    expect(screen.getByText('2')).toBeInTheDocument();
  });

  it('draws the broken pool with the would-be seal price and amplitude', () => {
    renderView(
      <AshareLimitPoolsView
        {...limitPoolsProps({
          kind: 'broken',
          limitPools: limitPools({
            kind: 'broken',
            items: [poolItem({ limitPrice: 16.8, amplitude: 8.5 })],
          }),
        })}
      />,
    );
    expect(screen.getByText('Limit price')).toBeInTheDocument();
    expect(screen.getByText('Amplitude')).toBeInTheDocument();
    expect(screen.getByText('16.80')).toBeInTheDocument();
    expect(screen.getByText('8.50%')).toBeInTheDocument();
  });

  it('says the pool is empty instead of drawing an empty table', () => {
    renderView(<AshareLimitPoolsView {...limitPoolsProps({ limitPools: limitPools({ count: 0, items: [] }) })} />);
    expect(screen.getByText('No stocks in this pool')).toBeInTheDocument();
    expect(screen.queryByRole('table')).toBeNull();
  });

  it('draws the loading skeleton on the first read', () => {
    renderView(<AshareLimitPoolsView {...limitPoolsProps({ limitPools: null, loading: true })} />);
    expect(screen.getByTestId('ashare-loading')).toBeInTheDocument();
  });

  it('draws the error state and retries', () => {
    const refetch = vi.fn();
    renderView(
      <AshareLimitPoolsView
        {...limitPoolsProps({ limitPools: null, error: new Error('boom'), refetch })}
      />,
    );
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('keeps the table up and marks the time stale', () => {
    renderView(<AshareLimitPoolsView {...limitPoolsProps({ stale: true })} />);
    expect(screen.getByText('常山北明')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
  });
});

// --- ashare.sentiment -----------------------------------------------------

function sentimentPoint(over: Partial<AshareSentimentTrendPoint> = {}): AshareSentimentTrendPoint {
  return {
    date: '2026-11-27',
    limitUpCount: 417,
    limitDownCount: 0,
    brokenCount: 42,
    maxBoards: 5,
    sealRate: 0.9085,
    promotionRate: 0.0923,
    yesterdayLimitUpPremium: 0.0123,
    losingEffect: 0.35,
    ...over,
  };
}

function sentiment(over: Partial<AshareSentiment> = {}): AshareSentiment {
  return {
    asOf: Date.UTC(2026, 10, 26, 7, 0, 0),
    stale: false,
    date: '2026-11-27',
    limitUpCount: 417,
    limitDownCount: 0,
    brokenCount: 42,
    touchedCount: 459,
    maxBoards: 5,
    boardDistribution: [
      { boards: 1, count: 380 },
      { boards: 2, count: 30 },
    ],
    sealRate: 0.9085,
    promotionRate: 0.0923,
    yesterdayLimitUpPremium: 0.0123,
    losingEffect: 0.35,
    yesterdayLimitUpCount: 65,
    trend: [sentimentPoint(), sentimentPoint({ date: '2026-11-26', limitUpCount: 300 })],
    ...over,
  };
}

function sentimentProps(over: Partial<AshareSentimentViewProps> = {}): AshareSentimentViewProps {
  return {
    ...idle,
    sentiment: sentiment(),
    asOf: Date.UTC(2026, 10, 26, 7, 0, 0),
    ...over,
  };
}

describe('ashare.sentiment', () => {
  it('draws the five figures and the recent trend', () => {
    renderView(<AshareSentimentView {...sentimentProps()} />);
    expect(screen.getByTestId('ashare-sentiment')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-sentiment-max-boards')).toHaveTextContent('5');
    expect(screen.getByTestId('ashare-sentiment-seal-rate')).toHaveTextContent('90.85%');
    expect(screen.getByTestId('ashare-sentiment-promotion-rate')).toHaveTextContent('9.23%');
    expect(screen.getByTestId('ashare-sentiment-premium')).toHaveTextContent('+1.23%');
    expect(screen.getByTestId('ashare-sentiment-losing-effect')).toHaveTextContent('35.00%');
    expect(screen.getByTestId('ashare-sentiment-trend').children).toHaveLength(2);
    expect(screen.getByTestId('ashare-sentiment-date')).toHaveTextContent('Nov 27, 2026');
    expect(screen.queryByTestId('ashare-sentiment-history-hint')).toBeNull();
  });

  it('shows — for a figure with no yesterday pool and never a zero', () => {
    renderView(
      <AshareSentimentView
        {...sentimentProps({
          sentiment: sentiment({
            promotionRate: null,
            yesterdayLimitUpPremium: null,
            losingEffect: null,
            yesterdayLimitUpCount: null,
          }),
        })}
      />,
    );
    expect(screen.getByTestId('ashare-sentiment-promotion-rate')).toHaveTextContent('—');
    expect(screen.getByTestId('ashare-sentiment-premium')).toHaveTextContent('—');
    expect(screen.getByTestId('ashare-sentiment-losing-effect')).toHaveTextContent('—');
    // "No history" is not "every limit-up broke even": nothing may read 0.
    expect(screen.queryByText('0.00%')).toBeNull();
    expect(screen.getByTestId('ashare-sentiment-history-hint')).toHaveTextContent(/local history/i);
  });

  it('says "no sentiment data" when the pools answered nothing', () => {
    renderView(<AshareSentimentView {...sentimentProps({ sentiment: null })} />);
    expect(screen.getByText('No sentiment data')).toBeInTheDocument();
    expect(screen.queryByTestId('ashare-sentiment')).toBeNull();
  });

  it('draws the loading skeleton on the first read', () => {
    renderView(<AshareSentimentView {...sentimentProps({ sentiment: null, loading: true })} />);
    expect(screen.getByTestId('ashare-loading')).toBeInTheDocument();
  });

  it('draws the error state and retries', () => {
    const refetch = vi.fn();
    renderView(
      <AshareSentimentView {...sentimentProps({ sentiment: null, error: new Error('boom'), refetch })} />,
    );
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('keeps the figures up and marks the time stale', () => {
    renderView(<AshareSentimentView {...sentimentProps({ stale: true })} />);
    expect(screen.getByTestId('ashare-sentiment-max-boards')).toHaveTextContent('5');
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
  });
});

// --- ashare.unusual -------------------------------------------------------

function unusualItem(over: Partial<AshareUnusualItem> = {}): AshareUnusualItem {
  return {
    time: '14:55:30',
    symbol: '002548.SZ',
    name: '金新农',
    type: 'big_buy',
    typeCode: 8193,
    info: '988400,4.87000,-0.086304,4813508.00',
    ...over,
  };
}

function unusual(over: Partial<AshareUnusual> = {}): AshareUnusual {
  return {
    asOf: Date.UTC(2026, 10, 29, 2, 12, 31),
    stale: false,
    types: [],
    count: 2,
    items: [
      unusualItem(),
      unusualItem({
        time: '14:54:02',
        symbol: '600519.SH',
        name: '贵州茅台',
        type: 'big_sell',
        typeCode: 8194,
        info: '1200,1680.00,-1.200000,2016000.00',
      }),
    ],
    ...over,
  };
}

function unusualProps(over: Partial<AshareUnusualViewProps> = {}): AshareUnusualViewProps {
  return {
    ...idle,
    unusual: unusual(),
    type: null,
    onTypeChange: vi.fn(),
    asOf: Date.UTC(2026, 10, 29, 2, 12, 31),
    ...over,
  };
}

describe('ashare.unusual', () => {
  it('lists the tape newest-first with translated type labels', () => {
    renderView(<AshareUnusualView {...unusualProps()} />);
    expect(screen.getByTestId('ashare-unusual')).toBeInTheDocument();
    expect(screen.getByText('14:55:30')).toBeInTheDocument();
    expect(screen.getByText('金新农')).toBeInTheDocument();
    // The filter's options carry the same labels as the rows, so scope to the
    // table for the row's own translation.
    const table = screen.getByRole('table');
    expect(within(table).getByText('Big buy')).toBeInTheDocument();
    expect(within(table).getByText('Big sell')).toBeInTheDocument();
    expect(screen.getByText('988400,4.87000,-0.086304,4813508.00')).toBeInTheDocument();
  });

  it('starts on every type and reports the chosen filter', () => {
    const onTypeChange = vi.fn();
    renderView(<AshareUnusualView {...unusualProps({ onTypeChange })} />);
    const select = screen.getByRole('combobox');
    expect(select).toHaveValue('');
    fireEvent.change(select, { target: { value: 'big_buy' } });
    expect(onTypeChange).toHaveBeenCalledWith('big_buy');
  });

  it('resolves a row that only carries the upstream type code', () => {
    renderView(
      <AshareUnusualView
        {...unusualProps({
          unusual: unusual({ items: [unusualItem({ type: null, typeCode: 4 })] }),
        })}
      />,
    );
    expect(within(screen.getByRole('table')).getByText('Sealed limit-up')).toBeInTheDocument();
  });

  it('says "no unusual activity" when the filtered tape is empty', () => {
    renderView(<AshareUnusualView {...unusualProps({ unusual: unusual({ count: 0, items: [] }) })} />);
    expect(screen.getByText('No unusual activity')).toBeInTheDocument();
    expect(screen.queryByRole('table')).toBeNull();
  });

  it('draws the loading skeleton on the first read', () => {
    renderView(<AshareUnusualView {...unusualProps({ unusual: null, loading: true })} />);
    expect(screen.getByTestId('ashare-loading')).toBeInTheDocument();
  });

  it('draws the error state and retries', () => {
    const refetch = vi.fn();
    renderView(
      <AshareUnusualView {...unusualProps({ unusual: null, error: new Error('boom'), refetch })} />,
    );
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('keeps the tape up and marks the time stale', () => {
    renderView(<AshareUnusualView {...unusualProps({ stale: true })} />);
    expect(screen.getByText('14:55:30')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
  });
});

// --- ashare.comboRisk -----------------------------------------------------

function comboRisk(over: Partial<AshareComboRisk> = {}): AshareComboRisk {
  return {
    asOf: Date.UTC(2026, 10, 29, 1, 31, 2),
    stale: false,
    source: 'eastmoney',
    window: 120,
    benchmark: '000300.SH',
    weights: [0.5, 0.3, 0.2],
    items: [
      { symbol: '600519.SH', name: '贵州茅台', weight: 0.5, volatility: 0.21, maxDrawdown: -0.12, sharpe: 1.1, beta: 0.9 },
      { symbol: '300750.SZ', name: '宁德时代', weight: 0.3, volatility: 0.32, maxDrawdown: -0.21, sharpe: 0.8, beta: 1.3 },
      { symbol: '000001.SZ', name: '平安银行', weight: 0.2, volatility: 0.18, maxDrawdown: -0.09, sharpe: 1.3, beta: 0.7 },
    ],
    portfolio: { volatility: 0.1834, maxDrawdown: -0.0912, sharpe: 1.42, beta: 0.87 },
    concentration: { top1: 0.5, top3: 1, hhi: 0.38 },
    matrix: {
      symbols: ['600519.SH', '300750.SZ', '000001.SZ'],
      corr: [
        [1, 0.35, -0.12],
        [0.35, 1, 0.05],
        [-0.12, 0.05, 1],
      ],
    },
    ...over,
  };
}

const COMBO_SYMBOLS = ['600519.SH', '300750.SZ', '000001.SZ'] as const;

function comboRiskProps(over: Partial<AshareComboRiskViewProps> = {}): AshareComboRiskViewProps {
  return {
    ...idle,
    comboRisk: comboRisk(),
    symbols: [...COMBO_SYMBOLS],
    weightMode: 'equal',
    weights: {},
    onWeightModeChange: vi.fn(),
    onWeightChange: vi.fn(),
    asOf: Date.UTC(2026, 10, 29, 1, 31, 2),
    ...over,
  };
}

/** A 422 with the endpoint's coded short-history detail. */
function insufficientHistoryError(available = 42, minimum = 60): Error {
  const err = new Error('Request failed with status code 422');
  Object.assign(err, {
    response: {
      status: 422,
      data: { detail: { code: 'insufficient_history', message: 'not enough history', minimum_days: minimum, available_days: available } },
    },
  });
  return err;
}

describe('ashare.comboRisk', () => {
  it('draws the portfolio metrics and the correlation heatmap', () => {
    renderView(<AshareComboRiskView {...comboRiskProps()} />);
    expect(screen.getByTestId('ashare-combo-risk')).toBeInTheDocument();
    expect(screen.getByText('18.34%')).toBeInTheDocument();
    expect(screen.getByText('-9.12%')).toBeInTheDocument();
    expect(screen.getByText('1.42')).toBeInTheDocument();
    expect(screen.getByText('0.87')).toBeInTheDocument();
    expect(screen.getByText('50.00%')).toBeInTheDocument();
    expect(screen.getByText('0.38')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-combo-risk-matrix')).toBeInTheDocument();
    expect(screen.getAllByTestId('ashare-combo-risk-cell')).toHaveLength(9);
    // Row and column axes both carry the short symbol.
    expect(screen.getAllByText('600519')).toHaveLength(2);
  });

  it('says there is no correlation data when the matrix came back empty', () => {
    renderView(
      <AshareComboRiskView
        {...comboRiskProps({ comboRisk: comboRisk({ matrix: { symbols: [], corr: [] } }) })}
      />,
    );
    expect(screen.getByTestId('ashare-combo-risk')).toBeInTheDocument();
    expect(screen.queryByTestId('ashare-combo-risk-matrix')).toBeNull();
    expect(screen.getByTestId('ashare-combo-risk-no-data')).toBeInTheDocument();
  });

  it('guides the reader to the watchlist when it is empty', () => {
    renderView(
      <AshareComboRiskView
        {...comboRiskProps({ comboRisk: null, symbols: [], loading: false, error: null })}
      />,
    );
    expect(screen.getByText('No combo risk')).toBeInTheDocument();
    expect(screen.getByText(/Add symbols to your watchlist/)).toBeInTheDocument();
    expect(screen.queryByTestId('ashare-combo-risk')).toBeNull();
  });

  it('draws the error state and retries', () => {
    const refetch = vi.fn();
    renderView(
      <AshareComboRiskView {...comboRiskProps({ comboRisk: null, error: new Error('boom'), refetch })} />,
    );
    expect(screen.getByTestId('ashare-error')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('keeps the figures up and marks the time stale', () => {
    renderView(<AshareComboRiskView {...comboRiskProps({ stale: true })} />);
    expect(screen.getByTestId('ashare-combo-risk')).toBeInTheDocument();
    expect(screen.getByTestId('ashare-as-of')).toHaveAttribute('data-stale');
  });

  it('draws the 422 short-history refusal as advice, not the generic error', () => {
    const refetch = vi.fn();
    renderView(
      <AshareComboRiskView
        {...comboRiskProps({ comboRisk: null, error: insufficientHistoryError(42, 60), refetch })}
      />,
    );
    expect(screen.getByTestId('ashare-combo-risk-insufficient')).toBeInTheDocument();
    expect(screen.getByText(/42 of 60 trading days/)).toBeInTheDocument();
    expect(screen.queryByTestId('ashare-error')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('switches between equal and custom weights', () => {
    const onWeightModeChange = vi.fn();
    renderView(<AshareComboRiskView {...comboRiskProps({ onWeightModeChange })} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Custom' }));
    expect(onWeightModeChange).toHaveBeenCalledWith('custom');
  });

  it('edits custom weights in watchlist order', () => {
    const onWeightChange = vi.fn();
    renderView(
      <AshareComboRiskView
        {...comboRiskProps({ weightMode: 'custom', weights: { '600519.SH': 0.5 }, onWeightChange })}
      />,
    );
    expect(screen.getByTestId('ashare-combo-risk-weights')).toBeInTheDocument();
    const inputs = screen.getAllByRole('spinbutton');
    expect(inputs).toHaveLength(COMBO_SYMBOLS.length);
    expect(inputs[0]).toHaveValue(0.5);
    expect(inputs[1]).toHaveValue(null);
    fireEvent.change(inputs[1], { target: { value: '2.5' } });
    expect(onWeightChange).toHaveBeenCalledWith('300750.SZ', 2.5);
  });

  it('keeps the split controls mounted while the new weighting is in flight', () => {
    const onWeightModeChange = vi.fn();
    renderView(
      <AshareComboRiskView
        {...comboRiskProps({
          comboRisk: null,
          loading: true,
          weightMode: 'custom',
          onWeightModeChange,
        })}
      />,
    );
    expect(screen.getByTestId('ashare-loading')).toBeInTheDocument();
    // The field the reader is typing into must not unmount when a weight edit
    // re-keys the query, and the mode tabs must still let them get back.
    expect(screen.getByTestId('ashare-combo-risk-weights')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('tab', { name: 'Equal' }));
    expect(onWeightModeChange).toHaveBeenCalledWith('equal');
  });
});
