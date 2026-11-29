import { newWidgetId } from './framework/ids';
import type { DashboardPrefs, RGLItem, WidgetInstance } from './types';
import { DASHBOARD_PREFS_VERSION } from './types';

export type PresetId =
  | 'assistant'
  | 'morning-brief'
  | 'researcher'
  | 'trader'
  | 'trader-tv'
  | 'portfolio-steward'
  | 'agent-desk'
  | 'ashare';

export interface PresetMeta {
  id: PresetId;
  popular?: boolean;
  /** Built-in page plugin that contributes this preset; absent means core. */
  pluginId?: 'market-center' | 'ashare-dashboard';
  /** i18n keys for the user-facing chrome. Required — render sites resolve
   *  via `t(key)`. Use a `dashboard.widgets.presets.<id>.<field>` shape so
   *  `keys.test.ts` picks them up automatically. */
  nameKey: string;
  tagKey: string;
  descriptionKey: string;
  bestForKey: string;
  /** Per-pill i18n keys; pill count is determined by this array's length. */
  pillKeys: string[];
}

const newId = newWidgetId;

function makePrefs(
  widgets: WidgetInstance[],
  layoutsLg: RGLItem[]
): Pick<DashboardPrefs, 'widgets' | 'layouts' | 'version'> {
  return {
    version: DASHBOARD_PREFS_VERSION,
    widgets,
    layouts: { lg: layoutsLg, md: layoutsLg },
  };
}

/**
 * ASSISTANT — the generic default.
 * The ask console is the top of the page, with the workspace picker and recent
 * threads right beside it and automations below. No markets, holdings, news or
 * earnings: those belong to the market-center plugin and arrive with it.
 */
export function assistantPreset(): Pick<DashboardPrefs, 'widgets' | 'layouts' | 'version'> {
  const convo = { id: newId('cv'), type: 'agent.conversation', config: {} };
  const picker = { id: newId('ws'), type: 'workspace.picker', config: { limit: 12 } };
  const threads = { id: newId('th'), type: 'threads.recent', config: { limit: 10 } };
  const automations = { id: newId('au'), type: 'automations.list', config: { limit: 8 } };

  const widgets = [convo, picker, threads, automations];
  const layouts: RGLItem[] = [
    { i: convo.id, x: 0, y: 0, w: 12, h: 20 },
    { i: picker.id, x: 0, y: 20, w: 8, h: 22 },
    { i: threads.id, x: 8, y: 20, w: 4, h: 22 },
    { i: automations.id, x: 0, y: 42, w: 12, h: 18 },
  ];
  return makePrefs(widgets, layouts);
}

/**
 * MORNING BRIEF — Default.
 * AI Daily Brief is the hero; markets overview anchors the top. The combined
 * portfolio + watchlist rail on the right gives a personal lens at a glance,
 * while news and earnings fill the canvas below for the full morning scan.
 * Agent input lives as the floating pill at the bottom; not a grid cell here.
 */
export function morningBriefPreset(): Pick<DashboardPrefs, 'widgets' | 'layouts' | 'version'> {
  const markets = { id: newId('mo'), type: 'markets.overview', config: {} };
  const brief = { id: newId('br'), type: 'insight.brief', config: { variant: 'latest' } };
  const holdings = { id: newId('pw'), type: 'personal.portfolioWatchlist', config: { defaultTab: 'watchlist', valuesHidden: false } };
  const news = { id: newId('nw'), type: 'news.feed', config: { source: 'market' } };
  const earnings = { id: newId('er'), type: 'calendar.earnings', config: {} };

  const widgets = [markets, brief, holdings, news, earnings];
  const layouts: RGLItem[] = [
    { i: markets.id, x: 0, y: 0, w: 12, h: 6 },
    { i: brief.id, x: 0, y: 6, w: 8, h: 10 },
    { i: holdings.id, x: 8, y: 6, w: 4, h: 16 },
    { i: news.id, x: 0, y: 16, w: 8, h: 18 },
    { i: earnings.id, x: 8, y: 22, w: 4, h: 14 },
  ];
  return makePrefs(widgets, layouts);
}

/**
 * RESEARCHER — Sources-first deep work.
 * The ask console leads the canvas; a tall market news rail on the right keeps
 * sources in view throughout the session. Brief, combined holdings + watchlist,
 * and a 2-week earnings calendar round out the working surface below.
 */
export function researcherPreset(): Pick<DashboardPrefs, 'widgets' | 'layouts' | 'version'> {
  const markets = { id: newId('mo'), type: 'markets.overview', config: {} };
  const agent = { id: newId('ag'), type: 'agent.conversation', config: {} };
  const news = { id: newId('nw'), type: 'news.feed', config: { source: 'market' } };
  const brief = { id: newId('br'), type: 'insight.brief', config: { variant: 'latest' } };
  const holdings = { id: newId('pw'), type: 'personal.portfolioWatchlist', config: { defaultTab: 'watchlist', valuesHidden: false } };
  const earnings = { id: newId('er'), type: 'calendar.earnings', config: { window: '2w', tickers: 'all' } };

  const widgets = [markets, agent, news, brief, holdings, earnings];
  const layouts: RGLItem[] = [
    { i: markets.id, x: 0, y: 0, w: 12, h: 6 },
    { i: agent.id, x: 0, y: 11, w: 8, h: 13 },
    { i: news.id, x: 8, y: 11, w: 4, h: 36 },
    { i: brief.id, x: 0, y: 24, w: 8, h: 18 },
    { i: holdings.id, x: 0, y: 42, w: 8, h: 16 },
    { i: earnings.id, x: 8, y: 47, w: 4, h: 14 },
  ];
  return makePrefs(widgets, layouts);
}

/**
 * TRADER — Multi-timeframe workstation.
 * A 2×2 chart grid stacks short-horizon candles (5m intraday, 30m over a
 * week) over longer area views (daily NVDA + daily SPY benchmark) so the
 * same symbol reads at four zoom levels at once. The combined portfolio +
 * watchlist and a wide news tape close the canvas. Floating agent input
 * covers quick queries.
 */
export function traderPreset(): Pick<DashboardPrefs, 'widgets' | 'layouts' | 'version'> {
  const markets = { id: newId('mo'), type: 'markets.overview', config: {} };
  const nvdaDay = { id: newId('ch'), type: 'chart.symbol', config: { symbol: 'NVDA', interval: '5min', chartType: 'candle' } };
  const nvdaWeek = { id: newId('ch'), type: 'chart.symbol', config: { symbol: 'NVDA', interval: '30min', chartType: 'candle' } };
  const nvdaQuarter = { id: newId('ch'), type: 'chart.symbol', config: { symbol: 'NVDA', interval: '1day', chartType: 'area' } };
  const spyQuarter = { id: newId('ch'), type: 'chart.symbol', config: { symbol: 'SPY', interval: '1day', chartType: 'area' } };
  const holdings = { id: newId('pw'), type: 'personal.portfolioWatchlist', config: { defaultTab: 'watchlist', valuesHidden: false } };
  const news = { id: newId('nw'), type: 'news.feed', config: { source: 'market' } };

  const widgets = [markets, nvdaDay, nvdaWeek, nvdaQuarter, spyQuarter, holdings, news];
  const layouts: RGLItem[] = [
    { i: markets.id, x: 0, y: 0, w: 12, h: 6 },
    { i: nvdaDay.id, x: 0, y: 11, w: 6, h: 22 },
    { i: nvdaWeek.id, x: 6, y: 11, w: 6, h: 22 },
    { i: nvdaQuarter.id, x: 0, y: 33, w: 6, h: 22 },
    { i: spyQuarter.id, x: 6, y: 33, w: 6, h: 22 },
    { i: holdings.id, x: 0, y: 55, w: 5, h: 18 },
    { i: news.id, x: 5, y: 55, w: 7, h: 18 },
  ];
  return makePrefs(widgets, layouts);
}

/**
 * TRADER (TV) — TradingView workstation.
 * All-TV layout: ticker tape anchor, stock heatmap hero, symbol spotlight +
 * movers side-by-side, economic events + technicals below, native mini-chart
 * grid closes the canvas. Existing `trader` preset is preserved unchanged —
 * users can pick either from the Presets dialog.
 */
export function traderTvPreset(): Pick<DashboardPrefs, 'widgets' | 'layouts' | 'version'> {
  // Empty `symbols` lets TickerTapeWidget compute its live seed at render
  // time (defaults + user's watchlist + portfolio, deduped). Hardcoding
  // here would bypass the watchlist/portfolio merge.
  const tape = { id: newId('tt'), type: 'tv.ticker-tape', config: { symbols: [], displayMode: 'adaptive' } };
  const heatmap = { id: newId('hm'), type: 'tv.stock-heatmap', config: { dataSource: 'SPX500', blockSize: 'market_cap_basic', blockColor: 'change' } };
  const spotlight = { id: newId('ss'), type: 'tv.symbol-spotlight', config: { symbol: 'NASDAQ:NVDA', range: '12M' } };
  const movers = { id: newId('mv'), type: 'tv.movers', config: { exchange: 'US', dataSource: 'AllUSA' } };
  const events = { id: newId('ev'), type: 'tv.economic-events', config: { importanceFilter: '-1,0,1', countryFilter: 'us,eu,jp,gb,cn' } };
  const technicals = { id: newId('ta'), type: 'tv.technicals', config: { symbol: 'NASDAQ:NVDA', interval: '1D' } };
  // Empty `symbols` lets the card seed from the dashboard's region (via the
  // watchlist when the reader has one), so this preset opens on A-shares for
  // an A-share dashboard instead of pinning US blue chips here.
  const miniGrid = { id: newId('mg'), type: 'markets.miniChartGrid', config: { symbols: [] } };

  const widgets = [tape, heatmap, spotlight, movers, events, technicals, miniGrid];
  const layouts: RGLItem[] = [
    { i: tape.id, x: 0, y: 0, w: 12, h: 4 },
    { i: heatmap.id, x: 0, y: 4, w: 12, h: 20 },
    { i: spotlight.id, x: 0, y: 24, w: 6, h: 22 },
    { i: movers.id, x: 6, y: 24, w: 6, h: 22 },
    { i: events.id, x: 0, y: 46, w: 6, h: 24 },
    { i: technicals.id, x: 6, y: 46, w: 6, h: 24 },
    { i: miniGrid.id, x: 0, y: 70, w: 12, h: 16 },
  ];
  return makePrefs(widgets, layouts);
}

/**
 * PORTFOLIO STEWARD — Wealth-first, actively tended.
 * Your top holding's daily chart anchors the left canvas; combined portfolio +
 * watchlist sit alongside; a portfolio-filtered news feed runs as a tall right
 * rail. The ask console and recent threads sit below for when you need to
 * dig into a position — so the book is surrounded by thinking surface.
 */
export function portfolioStewardPreset(): Pick<DashboardPrefs, 'widgets' | 'layouts' | 'version'> {
  const markets = { id: newId('mo'), type: 'markets.overview', config: {} };
  const topHolding = { id: newId('ch'), type: 'chart.symbol', config: { symbol: 'NVDA', interval: '1day', chartType: 'candle' } };
  const holdings = { id: newId('pw'), type: 'personal.portfolioWatchlist', config: { defaultTab: 'watchlist', valuesHidden: false } };
  const agent = { id: newId('ag'), type: 'agent.conversation', config: {} };
  const news = { id: newId('nw'), type: 'news.feed', config: { source: 'portfolio' } };
  const threads = { id: newId('th'), type: 'threads.recent', config: { workspaceId: 'all', limit: 15 } };

  const widgets = [markets, topHolding, holdings, agent, news, threads];
  const layouts: RGLItem[] = [
    { i: markets.id, x: 0, y: 0, w: 12, h: 6 },
    { i: topHolding.id, x: 0, y: 11, w: 8, h: 30 },
    { i: holdings.id, x: 8, y: 11, w: 4, h: 18 },
    { i: agent.id, x: 0, y: 41, w: 8, h: 13 },
    { i: news.id, x: 8, y: 41, w: 4, h: 31 },
    { i: threads.id, x: 0, y: 54, w: 8, h: 15 },
  ];
  return makePrefs(widgets, layouts);
}

/**
 * AGENT DESK — The agent's working surface.
 * Today's AI brief anchors the top as a wide reading surface; a full-width
 * ask console sits directly beneath — read, then ask. Workspaces + recent
 * threads form the navigation row; automations and the combined portfolio +
 * watchlist close the canvas as the personal working surface. No markets
 * overview — this preset is intentionally context-first, not tape-first.
 */
export function agentDeskPreset(): Pick<DashboardPrefs, 'widgets' | 'layouts' | 'version'> {
  const brief = { id: newId('br'), type: 'insight.brief', config: { variant: 'latest' } };
  const convo = { id: newId('cv'), type: 'agent.conversation', config: {} };
  const picker = { id: newId('ws'), type: 'workspace.picker', config: { limit: 12 } };
  const threads = { id: newId('th'), type: 'threads.recent', config: { limit: 10 } };
  const automations = { id: newId('au'), type: 'automations.list', config: { limit: 8 } };
  const holdings = { id: newId('pw'), type: 'personal.portfolioWatchlist', config: { defaultTab: 'watchlist', valuesHidden: false } };

  const widgets = [brief, convo, picker, threads, automations, holdings];
  const layouts: RGLItem[] = [
    { i: brief.id, x: 0, y: 0, w: 12, h: 20 },
    { i: convo.id, x: 0, y: 20, w: 12, h: 20 },
    { i: picker.id, x: 0, y: 40, w: 8, h: 22 },
    { i: threads.id, x: 8, y: 40, w: 4, h: 22 },
    { i: automations.id, x: 0, y: 62, w: 6, h: 18 },
    { i: holdings.id, x: 6, y: 62, w: 6, h: 16 },
  ];
  return makePrefs(widgets, layouts);
}

/**
 * A-SHARE BOARD — the A-share working screen (issue #104, ADR 0019; P1-A pools
 * and sentiment from ADR 0030).
 * The index strip opens the tape; the limit pools and the sentiment gauge take
 * the hero band, with the unusual tape under them at first glance. Breadth,
 * sector heat and volume-surge read the whole market at once below, then the
 * movers board and the selected symbol's technicals; the reader's own watchlist
 * with the agent desk closes the canvas above the data-health strip. No
 * TradingView embed: the US heatmap belongs to the US presets, and this board
 * only names the A-share contribution (its widgets also print when their
 * figures were last true).
 */
export function asharePreset(): Pick<DashboardPrefs, 'widgets' | 'layouts' | 'version'> {
  const indices = { id: newId('ai'), type: 'ashare.indices', config: {} };
  const limitPools = { id: newId('lp'), type: 'ashare.limitPools', config: {} };
  const sentiment = { id: newId('sn'), type: 'ashare.sentiment', config: {} };
  const unusual = { id: newId('un'), type: 'ashare.unusual', config: {} };
  const breadth = { id: newId('ab'), type: 'ashare.breadth', config: {} };
  const sectors = { id: newId('as'), type: 'ashare.sectorHeat', config: {} };
  const surge = { id: newId('av'), type: 'ashare.volumeSurge', config: { days: 5 } };
  const movers = { id: newId('am'), type: 'ashare.moversBoard', config: {} };
  const technicals = { id: newId('at'), type: 'ashare.technicals', config: { symbol: '600519.SH' } };
  const board = { id: newId('aw'), type: 'ashare.watchlistBoard', config: {} };
  const desk = { id: newId('ad'), type: 'ashare.agentDesk', config: {} };
  const health = { id: newId('ah'), type: 'ashare.health', config: {} };
  const combo = { id: newId('ac'), type: 'ashare.comboRisk', config: {} };

  const widgets = [
    indices,
    limitPools,
    sentiment,
    unusual,
    breadth,
    sectors,
    surge,
    movers,
    technicals,
    board,
    desk,
    health,
    combo,
  ];
  const layouts: RGLItem[] = [
    { i: indices.id, x: 0, y: 0, w: 12, h: 5 },
    // The pools and the sentiment gauge are the P1-A heroes: first after the tape.
    // The pool table is the tall one, so it holds the left column down to the
    // start of the breadth row.
    { i: limitPools.id, x: 0, y: 5, w: 6, h: 27 },
    { i: sentiment.id, x: 6, y: 5, w: 6, h: 13 },
    // The unusual tape is second glance: under the sentiment gauge.
    { i: unusual.id, x: 6, y: 18, w: 6, h: 14 },
    { i: breadth.id, x: 0, y: 32, w: 4, h: 10 },
    { i: sectors.id, x: 4, y: 32, w: 4, h: 13 },
    { i: surge.id, x: 8, y: 32, w: 4, h: 13 },
    { i: movers.id, x: 0, y: 45, w: 6, h: 16 },
    { i: technicals.id, x: 6, y: 45, w: 6, h: 22 },
    { i: board.id, x: 0, y: 67, w: 7, h: 18 },
    { i: desk.id, x: 7, y: 67, w: 5, h: 18 },
    { i: health.id, x: 0, y: 85, w: 12, h: 8 },
    // The whole watchlist read as one book closes the board (#172).
    { i: combo.id, x: 0, y: 93, w: 12, h: 20 },
  ];
  return makePrefs(widgets, layouts);
}

export const PRESETS_META: readonly PresetMeta[] = [
  {
    id: 'assistant',
    popular: true,
    nameKey: 'dashboard.widgets.presets.assistant.name',
    tagKey: 'dashboard.widgets.presets.assistant.tag',
    descriptionKey: 'dashboard.widgets.presets.assistant.description',
    bestForKey: 'dashboard.widgets.presets.assistant.bestFor',
    pillKeys: [
      'dashboard.widgets.presets.assistant.pills.askConsole',
      'dashboard.widgets.presets.assistant.pills.workspaces',
      'dashboard.widgets.presets.assistant.pills.recentThreads',
      'dashboard.widgets.presets.assistant.pills.automations',
    ],
  },
  {
    id: 'morning-brief',
    pluginId: 'market-center',
    popular: true,
    nameKey: 'dashboard.widgets.presets.morningBrief.name',
    tagKey: 'dashboard.widgets.presets.morningBrief.tag',
    descriptionKey: 'dashboard.widgets.presets.morningBrief.description',
    bestForKey: 'dashboard.widgets.presets.morningBrief.bestFor',
    pillKeys: [
      'dashboard.widgets.presets.morningBrief.pills.aiBrief',
      'dashboard.widgets.presets.morningBrief.pills.portfolioWatchlist',
      'dashboard.widgets.presets.morningBrief.pills.news',
      'dashboard.widgets.presets.morningBrief.pills.earnings',
      'dashboard.widgets.presets.morningBrief.pills.marketsOverview',
    ],
  },
  {
    id: 'ashare',
    pluginId: 'ashare-dashboard',
    popular: true,
    nameKey: 'dashboard.widgets.presets.ashare.name',
    tagKey: 'dashboard.widgets.presets.ashare.tag',
    descriptionKey: 'dashboard.widgets.presets.ashare.description',
    bestForKey: 'dashboard.widgets.presets.ashare.bestFor',
    pillKeys: [
      'dashboard.widgets.presets.ashare.pills.indices',
      'dashboard.widgets.presets.ashare.pills.limitPools',
      'dashboard.widgets.presets.ashare.pills.sentiment',
      'dashboard.widgets.presets.ashare.pills.unusual',
      'dashboard.widgets.presets.ashare.pills.breadth',
      'dashboard.widgets.presets.ashare.pills.sectorHeat',
      'dashboard.widgets.presets.ashare.pills.volumeSurge',
      'dashboard.widgets.presets.ashare.pills.movers',
      'dashboard.widgets.presets.ashare.pills.technicals',
      'dashboard.widgets.presets.ashare.pills.watchlist',
      'dashboard.widgets.presets.ashare.pills.agentDesk',
      'dashboard.widgets.presets.ashare.pills.health',
      'dashboard.widgets.presets.ashare.pills.comboRisk',
    ],
  },
  {
    id: 'agent-desk',
    pluginId: 'market-center',
    nameKey: 'dashboard.widgets.presets.agentDesk.name',
    tagKey: 'dashboard.widgets.presets.agentDesk.tag',
    descriptionKey: 'dashboard.widgets.presets.agentDesk.description',
    bestForKey: 'dashboard.widgets.presets.agentDesk.bestFor',
    pillKeys: [
      'dashboard.widgets.presets.agentDesk.pills.aiBrief',
      'dashboard.widgets.presets.agentDesk.pills.askConsole',
      'dashboard.widgets.presets.agentDesk.pills.workspaces',
      'dashboard.widgets.presets.agentDesk.pills.recentThreads',
      'dashboard.widgets.presets.agentDesk.pills.automations',
      'dashboard.widgets.presets.agentDesk.pills.holdingsWatchlist',
    ],
  },
  {
    id: 'researcher',
    pluginId: 'market-center',
    nameKey: 'dashboard.widgets.presets.researcher.name',
    tagKey: 'dashboard.widgets.presets.researcher.tag',
    descriptionKey: 'dashboard.widgets.presets.researcher.description',
    bestForKey: 'dashboard.widgets.presets.researcher.bestFor',
    pillKeys: [
      'dashboard.widgets.presets.researcher.pills.askConsole',
      'dashboard.widgets.presets.researcher.pills.marketNewsRail',
      'dashboard.widgets.presets.researcher.pills.aiBrief',
      'dashboard.widgets.presets.researcher.pills.portfolioWatchlist',
      'dashboard.widgets.presets.researcher.pills.earnings2w',
      'dashboard.widgets.presets.researcher.pills.marketsOverview',
    ],
  },
  {
    id: 'trader',
    pluginId: 'market-center',
    nameKey: 'dashboard.widgets.presets.trader.name',
    tagKey: 'dashboard.widgets.presets.trader.tag',
    descriptionKey: 'dashboard.widgets.presets.trader.description',
    bestForKey: 'dashboard.widgets.presets.trader.bestFor',
    pillKeys: [
      'dashboard.widgets.presets.trader.pills.chartX4',
      'dashboard.widgets.presets.trader.pills.multiTimeframe',
      'dashboard.widgets.presets.trader.pills.portfolioWatchlist',
      'dashboard.widgets.presets.trader.pills.newsFeed',
      'dashboard.widgets.presets.trader.pills.marketsOverview',
    ],
  },
  {
    id: 'trader-tv',
    pluginId: 'market-center',
    nameKey: 'dashboard.widgets.presets.traderTv.name',
    tagKey: 'dashboard.widgets.presets.traderTv.tag',
    descriptionKey: 'dashboard.widgets.presets.traderTv.description',
    bestForKey: 'dashboard.widgets.presets.traderTv.bestFor',
    pillKeys: [
      'dashboard.widgets.presets.traderTv.pills.tickerTape',
      'dashboard.widgets.presets.traderTv.pills.stockHeatmap',
      'dashboard.widgets.presets.traderTv.pills.symbolSpotlight',
      'dashboard.widgets.presets.traderTv.pills.marketMovers',
      'dashboard.widgets.presets.traderTv.pills.economicEvents',
      'dashboard.widgets.presets.traderTv.pills.technicals',
      'dashboard.widgets.presets.traderTv.pills.miniChartGrid',
    ],
  },
  {
    id: 'portfolio-steward',
    pluginId: 'market-center',
    nameKey: 'dashboard.widgets.presets.portfolioSteward.name',
    tagKey: 'dashboard.widgets.presets.portfolioSteward.tag',
    descriptionKey: 'dashboard.widgets.presets.portfolioSteward.description',
    bestForKey: 'dashboard.widgets.presets.portfolioSteward.bestFor',
    pillKeys: [
      'dashboard.widgets.presets.portfolioSteward.pills.topHoldingChart',
      'dashboard.widgets.presets.portfolioSteward.pills.portfolioWatchlist',
      'dashboard.widgets.presets.portfolioSteward.pills.newsPortfolio',
      'dashboard.widgets.presets.portfolioSteward.pills.askConsole',
      'dashboard.widgets.presets.portfolioSteward.pills.recentThreads',
      'dashboard.widgets.presets.portfolioSteward.pills.markets',
    ],
  },
];

const PRESET_FACTORIES: Record<PresetId, () => Pick<DashboardPrefs, 'widgets' | 'layouts' | 'version'>> = {
  assistant: assistantPreset,
  'morning-brief': morningBriefPreset,
  researcher: researcherPreset,
  trader: traderPreset,
  'trader-tv': traderTvPreset,
  'portfolio-steward': portfolioStewardPreset,
  'agent-desk': agentDeskPreset,
  ashare: asharePreset,
};

/**
 * The layout of a user who has saved none. The assistant canvas is the core
 * default; the market-center plugin asks for Morning brief explicitly. Fixed
 * widget ids, because it can be drawn many times before anything saves it and
 * the dashboard remembers a widget's last loaded shape by id.
 */
export function defaultLayout(presetId: PresetId = 'assistant'): Pick<DashboardPrefs, 'widgets' | 'layouts' | 'version'> {
  const preset = getPreset(presetId);
  const ids = new Map(preset.widgets.map((w) => [w.id, `default-${w.type}`]));
  const rename = (items: RGLItem[] | undefined) => items?.map((l) => ({ ...l, i: ids.get(l.i) ?? l.i }));
  return {
    ...preset,
    widgets: preset.widgets.map((w) => ({ ...w, id: ids.get(w.id) ?? w.id })),
    layouts: { lg: rename(preset.layouts.lg), md: rename(preset.layouts.md) },
  };
}

export function getPreset(id: PresetId): Pick<DashboardPrefs, 'widgets' | 'layouts' | 'version'> {
  return PRESET_FACTORIES[id]();
}
