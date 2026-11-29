// @vitest-environment jsdom
/**
 * `knowledge.relatedStock` says what the vault knows about the reader's own
 * symbols: the notes for those symbols, newest first, with the symbol that
 * named each one. These are the view's states; the merge itself is tested as a
 * pure function in `pages/Knowledge/utils/__tests__/related.test.ts`.
 */
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { MemoryRouter } from 'react-router';
import type { ReactElement } from 'react';

import '@/test/domEnv';
import i18n, { initI18n } from '@/i18n';
import enUS from '@/locales/en-US.json';
import zhCN from '@/locales/zh-CN.json';
import { KnowledgeRelatedStockView } from '../KnowledgeRelatedStockWidget';
import type { KnowledgeRelatedStockViewProps } from '../KnowledgeRelatedStockWidget';
import { summarizeRelatedQueries } from '@/pages/Knowledge/utils/related';
import type { RelatedNote } from '@/pages/Knowledge/utils/related';

beforeAll(async () => {
  // The repo's vitest setup is not wired into a config yet; hand this file both
  // catalogs so `t()` returns real strings.
  await initI18n({ 'en-US': { translation: enUS }, 'zh-CN': { translation: zhCN } });
  await i18n.changeLanguage('en-US');
});

afterEach(cleanup);

const note = (over: Partial<RelatedNote> = {}): RelatedNote => ({
  path: 'entities/600519-贵州茅台.md',
  title: '贵州茅台',
  type: 'entity',
  updated: '2026-11-29T01:00:00Z',
  symbols: ['600519.SH'],
  ...over,
});

function props(over: Partial<KnowledgeRelatedStockViewProps> = {}): KnowledgeRelatedStockViewProps {
  return {
    notes: [note()],
    loading: false,
    error: null,
    partialError: false,
    hasSymbols: true,
    refetch: vi.fn(),
    ...over,
  };
}

function renderView(ui: ReactElement) {
  return render(<MemoryRouter>{ui}</MemoryRouter>);
}

describe('knowledge.relatedStock', () => {
  it('draws each note with its kind, the symbols that named it and its time', () => {
    renderView(<KnowledgeRelatedStockView {...props()} />);
    expect(screen.getByTestId('knowledge-related-stock')).toBeInTheDocument();
    expect(screen.getByText('贵州茅台')).toBeInTheDocument();
    expect(screen.getByText('entity')).toBeInTheDocument();
    expect(screen.getByText('600519.SH')).toBeInTheDocument();
  });

  it('lists both symbols when two of them named the same note', () => {
    renderView(
      <KnowledgeRelatedStockView {...props({ notes: [note({ symbols: ['600519.SH', '000858.SZ'] })] })} />,
    );
    expect(screen.getByText('600519.SH · 000858.SZ')).toBeInTheDocument();
  });

  it('asks for a symbol when the board has none', () => {
    renderView(<KnowledgeRelatedStockView {...props({ notes: [], hasSymbols: false })} />);
    expect(screen.getByText(/add a symbol/i)).toBeInTheDocument();
  });

  it('says nothing is related yet when the symbols have no notes', () => {
    renderView(<KnowledgeRelatedStockView {...props({ notes: [] })} />);
    expect(screen.getByText('No related notes yet')).toBeInTheDocument();
  });

  it('draws the error state and retries', () => {
    const refetch = vi.fn();
    renderView(
      <KnowledgeRelatedStockView {...props({ notes: [], error: new Error('boom'), refetch })} />,
    );
    expect(screen.getByTestId('knowledge-related-error')).toBeInTheDocument();
    const retry = screen.getByRole('button', { name: /retry/i });
    expect(retry.className).toContain('tap-target');
    fireEvent.click(retry);
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('keeps successful rows and offers retry when only some symbols fail', () => {
    const refetch = vi.fn();
    renderView(
      <KnowledgeRelatedStockView
        {...props({ error: new Error('boom'), partialError: true, refetch })}
      />,
    );
    expect(screen.getByTestId('knowledge-related-partial-error')).toBeInTheDocument();
    expect(screen.getByText('贵州茅台')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /retry/i }));
    expect(refetch).toHaveBeenCalledOnce();
  });

  it('does not call a partial lookup empty while a symbol failed', () => {
    renderView(
      <KnowledgeRelatedStockView
        {...props({ notes: [], error: new Error('boom'), partialError: true })}
      />,
    );
    expect(screen.getByTestId('knowledge-related-partial-error')).toBeInTheDocument();
    expect(screen.queryByText('No related notes yet')).not.toBeInTheDocument();
  });

  it('marks its small controls as tap targets', () => {
    renderView(<KnowledgeRelatedStockView {...props()} />);
    expect(screen.getByRole('button', { name: 'All' }).className).toContain('tap-target');
  });

  it('shows the loading state', () => {
    renderView(<KnowledgeRelatedStockView {...props({ notes: [], loading: true })} />);
    expect(screen.getByText(/reading related notes/i)).toBeInTheDocument();
  });
});

describe('summarizeRelatedQueries', () => {
  it('reports a partial failure when one query fails and another answers', () => {
    const summary = summarizeRelatedQueries([
      { isPending: false, isError: true, isSuccess: false, error: new Error('boom') },
      { isPending: false, isError: false, isSuccess: true, error: null },
    ]);
    expect(summary).toMatchObject({ loading: false, partialError: true });
    expect(summary.error).toBeInstanceOf(Error);
  });

  it('keeps the load state while any query is still pending', () => {
    const summary = summarizeRelatedQueries([
      { isPending: true, isError: false, isSuccess: false, error: null },
      { isPending: false, isError: true, isSuccess: false, error: new Error('boom') },
    ]);
    expect(summary.loading).toBe(true);
  });

  it('reports no error when every query answered', () => {
    const summary = summarizeRelatedQueries([
      { isPending: false, isError: false, isSuccess: true, error: null },
      { isPending: false, isError: false, isSuccess: true, error: null },
    ]);
    expect(summary).toEqual({ loading: false, error: null, partialError: false });
  });
});
