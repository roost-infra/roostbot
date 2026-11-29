/**
 * The reported symptom of #152, at the boundary the reader sees: a turn that
 * has ended folds its working away, and a market card was folded with it. The
 * card draws while the turn streams (`fold: 'live'` draws every block) and was
 * gone once it settled (`fold: 'collapsed'`), with the data still in the
 * artifact behind the fold row.
 *
 * `contentProjection.foldRole.test.ts` pins the product split (which card
 * types survive); this pins that the split reaches the screen, that a
 * retained card still opens its chart, and that a run of market cards still
 * reads as one card.
 */
import React from 'react';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen } from '@testing-library/react';
import { MessageContentSegments } from '../MessageContentSegments';
import { TranscriptDisplayContext } from '@/lib/transcriptDisplay';
import type { ContentSegmentRecord, FoldState, ToolCallProcessRecord } from '../types';

const openChart = vi.hoisted(() => vi.fn());

vi.mock('@/hooks/useUser', () => ({ useUser: () => ({ user: null }) }));
vi.mock('@/contexts/ThemeContext', () => ({ useTheme: () => ({ theme: 'light' }) }));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock('../../Markdown', () => ({
  default: ({ content }: { content: string }) => <div data-testid="markdown-content">{content}</div>,
}));
vi.mock('../../ActivityBlock', () => ({ default: () => <div data-testid="activity-block" /> }));
// The card's own click route is `openCardTarget`, which the components read
// from this context. Only the chart handler is wanted here.
vi.mock('../MessageActionsContext', async (importActual) => ({
  ...(await importActual<Record<string, unknown>>()),
  useMessageActions: () => ({ onOpenChart: openChart }),
}));
// The real quote card needs a live provider; the renderer under test is the
// list, so a stand-in with the card's one prop is enough.
vi.mock('../../charts/InlineArtifactCards', async (importActual) => ({
  ...(await importActual<Record<string, unknown>>()),
  INLINE_ARTIFACT_MAP: {
    quote: ({ artifact, onClick }: { artifact: { quotes?: { symbol: string }[] }; onClick?: () => void }) => (
      <button data-testid={`quote-${artifact.quotes?.[0]?.symbol ?? 'none'}`} onClick={onClick} />
    ),
    stock_screener: ({ onClick }: { onClick?: () => void }) => <button data-testid="screener-card" onClick={onClick} />,
  },
}));

/** A quote and a screener result: the card that stays, and the table that folds. */
function quoteProc(id: string, symbol: string, order: number): ToolCallProcessRecord {
  return {
    toolName: 'get_quote',
    toolCall: { id, name: 'get_quote', args: { symbol } },
    toolCallResult: { content: 'Quote', artifact: { type: 'quote', symbol, quotes: [{ symbol, price: 1 }] } },
    isInProgress: false,
    isComplete: true,
    order,
  };
}

const SEGMENTS = [
  { type: 'tool_call', toolCallId: 't1', order: 0 },
  { type: 'tool_call', toolCallId: 't2', order: 1 },
  { type: 'text', content: 'Done.', order: 2 },
] as ContentSegmentRecord[];

const PROCS: Record<string, ToolCallProcessRecord> = {
  t1: quoteProc('t1', 'AAPL', 0),
  t2: {
    toolName: 'screen_stocks',
    toolCall: { id: 't2', name: 'screen_stocks', args: {} },
    toolCallResult: { content: 'Screened', artifact: { type: 'stock_screener', rows: [] } },
    isInProgress: false,
    isComplete: true,
    order: 1,
  },
};

function view(
  fold: FoldState,
  segments: ContentSegmentRecord[] = SEGMENTS,
  procs: Record<string, ToolCallProcessRecord> = PROCS,
) {
  return render(
    <TranscriptDisplayContext.Provider value={{ turnDisplay: 'lean', streamingMode: 'token' }}>
      <MessageContentSegments
        segments={segments}
        reasoningProcesses={{}}
        toolCallProcesses={procs}
        todoListProcesses={{}}
        subagentTasks={{}}
        isStreaming={false}
        fold={fold}
        isTurnTail
      />
    </TranscriptDisplayContext.Provider>,
  );
}

describe('a market card on a settled turn', () => {
  beforeEach(() => { openChart.mockClear(); });

  it('is drawn with the working shut, beside the table that stays folded', () => {
    view('collapsed');
    expect(screen.getByTestId('quote-AAPL')).toBeTruthy();
    // The screener card is process: its fold panel mounts nothing shut.
    expect(screen.queryByTestId('screener-card')).toBeNull();
  });

  it('opens the live chart when clicked', () => {
    view('collapsed');
    screen.getByTestId('quote-AAPL').click();
    expect(openChart).toHaveBeenCalledWith({ symbol: 'AAPL' });
  });

  it('draws the folded table once the working is opened', () => {
    view('expanded');
    expect(screen.getByTestId('quote-AAPL')).toBeTruthy();
    expect(screen.getByTestId('screener-card')).toBeTruthy();
  });

  it('keeps drawing a run of quotes as one card', () => {
    // Two quotes in one turn drew as one box while they were folded lookups;
    // retaining them after the turn must not split the run in two.
    const segments = [
      { type: 'tool_call', toolCallId: 't1', order: 0 },
      { type: 'tool_call', toolCallId: 't3', order: 1 },
    ] as ContentSegmentRecord[];
    view('collapsed', segments, { t1: quoteProc('t1', 'AAPL', 0), t3: quoteProc('t3', 'TSLA', 1) });
    expect(screen.getByTestId('quote-AAPL').parentElement?.hasAttribute('data-card-join')).toBe(false);
    expect(screen.getByTestId('quote-TSLA').parentElement?.hasAttribute('data-card-join')).toBe(true);
  });
});
