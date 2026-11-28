// @vitest-environment jsdom
/**
 * The composer usage line's three states (issue #39): with data, with none,
 * and the narrow-screen icon. The view is pure so these run without a
 * QueryClient or a real media query.
 */
import '@/test/domEnv';
import { afterEach, beforeAll, describe, expect, it } from 'vitest';
import { cleanup, screen } from '@testing-library/react';

import { renderWithProviders } from '@/test/utils';
import i18n, { initI18n } from '@/i18n';
import enUS from '@/locales/en-US.json';
import zhCN from '@/locales/zh-CN.json';
import type { ThreadUsage } from '@/types/api';

import { ThreadUsageBarView, hasUsageData } from '../ThreadUsageBar';

const usage: ThreadUsage = {
  turns: 459,
  steps: 4581,
  input_tokens: 210_000,
  output_tokens: 22_000,
  cache_read_tokens: 199_000,
  cache_write_tokens: 0,
  cache_hit_ratio: 0.996,
  tokens_per_sec: 211.4,
  context_window: 65_536,
  context_used_tokens: 36_000,
  context_used_pct: 0.55,
  model: 'deepseek-chat',
};

// The global setup starts i18n without waiting (the app loads catalogs
// lazily); this file needs the zh-CN strings before the first render, so it
// initializes with both catalogs handed over synchronously.
beforeAll(async () => {
  await initI18n({
    'en-US': { translation: enUS },
    'zh-CN': { translation: zhCN },
  });
  await i18n.changeLanguage('zh-CN');
});

// The shared setup file is not wired into a vitest config in this repo, so
// DOM cleanup is per file.
afterEach(cleanup);

describe('hasUsageData', () => {
  it('is false only when nothing was ever recorded', () => {
    expect(hasUsageData(null)).toBe(false);
    expect(hasUsageData({ ...usage, turns: 0, steps: 0, input_tokens: 0, output_tokens: 0 })).toBe(false);
    expect(hasUsageData({ ...usage, turns: 0, steps: 0 })).toBe(true);
  });
});

describe('ThreadUsageBarView', () => {
  it('renders the whole line with formatted numbers', () => {
    renderWithProviders(<ThreadUsageBarView usage={usage} narrow={false} />);

    expect(screen.getByText(/459 轮/)).toBeTruthy();
    expect(screen.getByText(/4581 步/)).toBeTruthy();
    expect(screen.getByText(/211\.4 tok\/s/)).toBeTruthy();
    // input + output; cache reads are a subset of input, not extra tokens.
    expect(screen.getByText(/232k tok/)).toBeTruthy();
    expect(screen.getByText(/缓存命中 99\.6%/)).toBeTruthy();
    expect(screen.getByText('55%')).toBeTruthy();
  });

  it('renders nothing when there is no data', () => {
    const { container } = renderWithProviders(
      <ThreadUsageBarView usage={null} narrow={false} />,
    );
    expect(container).toBeEmptyDOMElement();
  });

  it('renders nothing for an all-zero response', () => {
    const empty: ThreadUsage = {
      ...usage,
      turns: 0,
      steps: 0,
      input_tokens: 0,
      output_tokens: 0,
      cache_read_tokens: 0,
      cache_write_tokens: 0,
      cache_hit_ratio: null,
      tokens_per_sec: null,
      context_used_tokens: 0,
      context_used_pct: null,
    };
    const { container } = renderWithProviders(
      <ThreadUsageBarView usage={empty} narrow={false} />,
    );
    expect(container).toBeEmptyDOMElement();
  });

  it('folds to an icon on narrow screens', () => {
    renderWithProviders(<ThreadUsageBarView usage={usage} narrow />);

    expect(screen.queryByText(/459 轮/)).toBeNull();
    expect(screen.getByRole('img', { name: '对话用量' })).toBeTruthy();
  });

  it('omits the cache segment when the ratio is unknown', () => {
    renderWithProviders(
      <ThreadUsageBarView
        usage={{ ...usage, cache_hit_ratio: null, context_used_pct: null }}
        narrow={false}
      />,
    );
    expect(screen.queryByText(/缓存命中/)).toBeNull();
    expect(screen.getByText(/232k tok/)).toBeTruthy();
    expect(screen.queryByText('55%')).toBeNull();
  });
});
