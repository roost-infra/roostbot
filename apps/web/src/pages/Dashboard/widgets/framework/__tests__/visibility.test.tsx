// @vitest-environment jsdom
/**
 * A widget whose capability is off must not be mounted at all — the saved
 * layout keeps the cell, but nothing runs its data hooks. News is the case the
 * probe found (8x `GET /api/v1/news -> 503` on a dashboard that still drew the
 * feed), so this pins the filter itself and the market widget's in-place
 * "not enabled" state.
 */
import '@/test/domEnv';
import { describe, it, expect, vi } from 'vitest';
import { screen } from '@testing-library/react';
import { renderWithProviders, createTestQueryClient, seedFeatures } from '@/test/utils';
import type { FeatureState } from '@/types/api';

// jsdom has no layout, and the widget index pulls in the chat input, whose
// module reads matchMedia at import time. The visibility logic is what this
// file exercises, not viewport detection.
vi.mock('@/hooks/useIsMobile', () => ({ useIsMobile: () => false }));

vi.mock('../../framework/DashboardDataContext', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../framework/DashboardDataContext')>()),
  useDashboardContext: () => ({ dashboard: { indices: [], indicesLoading: false } }),
}));
vi.mock('../../framework/contextSnapshot', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../framework/contextSnapshot')>()),
  useWidgetContextExport: () => undefined,
}));

import '../../index'; // register every widget
import { filterVisibleWidgets } from '../visibility';
import { getWidget } from '../WidgetRegistry';

function featuresOf(keys: string[]): FeatureState[] {
  return keys.map((key) => ({
    key,
    label: key,
    description: '',
    tradeoffs: null,
    enabled: true,
    gate: 'none',
    min_tier: null,
    user_override: null,
  }));
}

const WIDGETS = [
  { id: 'cv-1', type: 'agent.conversation', config: {} },
  { id: 'nw-1', type: 'news.feed', config: {} },
  { id: 'mo-1', type: 'markets.overview', config: {} },
];
const MARKET_PLUGIN = new Set(['market-center']);

describe('dashboard widget visibility', () => {
  it('drops the news widget (so it is never mounted) while news is off', () => {
    const visible = filterVisibleWidgets(WIDGETS, {
      enabledPlugins: MARKET_PLUGIN,
      features: featuresOf([]),
    });

    expect(visible.map((w) => w.type)).not.toContain('news.feed');
    // Core widgets are unaffected.
    expect(visible.map((w) => w.type)).toContain('agent.conversation');
  });

  it('keeps the news widget when the flag is on', () => {
    const visible = filterVisibleWidgets(WIDGETS, {
      enabledPlugins: MARKET_PLUGIN,
      features: featuresOf(['news']),
    });

    expect(visible.map((w) => w.type)).toContain('news.feed');
  });

  it('still hides market-center widgets when the page plugin is off', () => {
    const visible = filterVisibleWidgets(WIDGETS, {
      enabledPlugins: new Set(),
      features: featuresOf(['news', 'market']),
    });

    expect(visible.map((w) => w.type)).toEqual(['agent.conversation']);
  });
});

describe('markets overview with market data off', () => {
  it('says "not enabled" instead of drawing empty index cards', () => {
    const definition = getWidget('markets.overview');
    if (!definition) throw new Error('markets.overview not registered');
    const Component = definition.component;

    const client = seedFeatures(createTestQueryClient(), []);
    renderWithProviders(
      <Component instance={{ id: 'mo-1', type: 'markets.overview', config: {} }} updateConfig={vi.fn()} />,
      { queryClient: client },
    );

    expect(screen.getByTestId('feature-off')).toBeInTheDocument();
  });
});
