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
import type {
  AshareBreadth,
  AshareHealth,
  AshareIndicators,
  AshareRank,
  AshareSectors,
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
