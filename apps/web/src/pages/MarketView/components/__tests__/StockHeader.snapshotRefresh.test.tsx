// @vitest-environment jsdom
/**
 * With the realtime socket off (`market_ws=false`) the quote is a snapshot, not
 * a feed with a measurable delay: the header's session word must say the 5 s
 * refresh instead of "Delayed". The key is asserted rather than the English
 * copy, so the test does not pin one locale.
 */
import { describe, it, expect, vi } from 'vitest';
import '@/test/domEnv';
import { render, screen } from '@testing-library/react';
import React from 'react';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));

import StockHeader from '../StockHeader';
import { deriveStockQuote, type StockQuoteInputs } from '../../hooks/useStockQuoteModel';

const inputs = (overrides: Partial<StockQuoteInputs> = {}): StockQuoteInputs => ({
  symbol: 'AMD',
  stockInfo: null,
  realTimePrice: null,
  quoteData: null,
  snapshot: null,
  marketStatus: { providers: [] },
  wsStatus: 'disabled',
  ...overrides,
});

function renderHeader(overrides: Partial<StockQuoteInputs> = {}) {
  const merged = inputs(overrides);
  return render(
    <StockHeader
      symbol={merged.symbol}
      quote={deriveStockQuote(merged)}
      chartMeta={null}
      onToggleOverview={() => {}}
      wsStatus={merged.wsStatus}
      wsHasData={merged.wsHasData}
    />,
  );
}

describe('StockHeader session word', () => {
  it('says 5s refresh, not Delayed, when the realtime feed is disabled', () => {
    renderHeader();
    expect(screen.getByText('marketView.quote.snapshotRefresh')).toBeInTheDocument();
    expect(screen.queryByText('marketView.quote.delayed')).not.toBeInTheDocument();
  });

  it('keeps the delayed word for a transport that is merely disconnected', () => {
    renderHeader({ wsStatus: 'disconnected' });
    expect(screen.getByText('marketView.quote.delayed')).toBeInTheDocument();
  });

  it('lets a declared freshness tier name the delay', () => {
    renderHeader({ snapshot: { symbol: 'AMD', source: 'fmp', tier: 'delayed_15m' } });
    expect(screen.getByText('marketView.header.statusDelayed15m')).toBeInTheDocument();
  });
});
